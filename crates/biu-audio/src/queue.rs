//! Play queue state machine (Order / Loop / Single / Shuffle).

use biu_core::models::{PlayMode, TrackItem, TrackSource};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// Result of [`PlayQueue::remove`].
#[derive(Debug, Clone, PartialEq)]
pub struct Removed {
    pub item: TrackItem,
    /// The removed item was the current track; the caller should start `current()` (if any).
    pub was_current: bool,
}

#[derive(Debug, Clone)]
pub struct PlayQueue {
    items: Vec<TrackItem>,
    current_index: Option<usize>,
    next_id: Option<String>,
    mode: PlayMode,
    /// Shuffle permutation of item indices; `shuffle_order[shuffle_pos] == current_index`.
    shuffle_order: Vec<usize>,
    shuffle_pos: usize,
    rng: u64,
}

impl Default for PlayQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl PlayQueue {
    /// Empty queue with a time-based shuffle seed.
    pub fn new() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        Self::with_seed(seed)
    }

    /// Empty queue with a fixed shuffle seed (deterministic shuffle order).
    pub fn with_seed(seed: u64) -> Self {
        Self {
            items: Vec::new(),
            current_index: None,
            next_id: None,
            mode: PlayMode::default(),
            shuffle_order: Vec::new(),
            shuffle_pos: 0,
            rng: seed | 1,
        }
    }

    pub fn items(&self) -> &[TrackItem] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current_index
    }

    pub fn current(&self) -> Option<&TrackItem> {
        self.current_index.and_then(|i| self.items.get(i))
    }

    pub fn next_id(&self) -> Option<&str> {
        self.next_id.as_deref()
    }

    pub fn set_next_id(&mut self, id: &str) {
        self.next_id = self
            .index_of(id)
            .filter(|&index| Some(index) != self.current_index)
            .map(|_| id.to_owned());
    }

    pub fn mode(&self) -> PlayMode {
        self.mode
    }

    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.items.iter().position(|t| t.id == id)
    }

    /// Replace the queue and select the requested track, even if grouped or deduplicated.
    pub fn set_queue(&mut self, items: Vec<TrackItem>, start_index: usize) -> Option<&TrackItem> {
        let selected = items
            .get(start_index.min(items.len().saturating_sub(1)))
            .cloned();
        self.items = grouped_tracks(items);
        self.current_index = selected.as_ref().and_then(|track| self.track_index(track));
        self.next_id = None;
        self.rebuild_shuffle();
        self.current()
    }

    /// Select an existing track or insert it without splitting a video block.
    pub fn play_or_insert(&mut self, track: TrackItem) -> &TrackItem {
        let at = self.after_current_block();
        let idx = self.upsert(track, at);
        self.select(idx);
        self.rebuild_shuffle();
        &self.items[idx]
    }

    /// Schedule a track to play next, moving its entire video block when necessary.
    pub fn insert_next(&mut self, track: TrackItem) {
        let at = self.after_current_block();
        let index = self.upsert(track, at);
        let block = self.block_at(index);
        if let Some(current) = self.current_index {
            if current == index {
                return;
            }
            self.next_id = Some(self.items[index].id.clone());
            if !block.contains(&current) {
                let before_current = block.end <= current;
                let tracks: Vec<_> = self.items.drain(block).collect();
                if before_current {
                    self.current_index = Some(current - tracks.len());
                }
                let at = self.after_current_block();
                self.items.splice(at..at, tracks);
            }
        } else {
            self.select(index);
        }
        self.rebuild_shuffle();
    }

    /// Append tracks not already in the queue. Returns how many were added.
    pub fn append(&mut self, tracks: impl IntoIterator<Item = TrackItem>) -> usize {
        let mut added = 0;
        let mut shifted_indices = false;
        for t in tracks {
            if self.track_index(&t).is_none() {
                let at = self.insert(t, self.items.len());
                shifted_indices |= at + 1 < self.items.len();
                added += 1;
            }
        }
        if shifted_indices {
            self.rebuild_shuffle();
        } else if added > 0 {
            self.extend_shuffle();
        }
        added
    }

    /// Replace the current unresolved video with its pages, keeping the first page's queue ID.
    pub fn expand_current_video(
        &mut self,
        id: &str,
        mut pages: Vec<TrackItem>,
    ) -> Option<&TrackItem> {
        let current = self.current_index?;
        let track = &self.items[current];
        let TrackSource::BiliVideo { cid: 0, .. } = track.source else {
            return None;
        };
        let first = pages.first_mut()?;
        if track.id != id || video_bvid(track) != video_bvid(first) || video_page(first).is_none() {
            return None;
        }
        first.id = id.to_owned();
        let block = self.block_at(current);
        let start = block.start;
        let expanded = grouped_tracks(
            pages.into_iter().chain(
                self.items[block.clone()]
                    .iter()
                    .filter(|track| track.id != id)
                    .cloned(),
            ),
        );
        self.items.splice(block, expanded);
        self.select(start);
        if self
            .next_id
            .as_deref()
            .is_some_and(|id| self.index_of(id).is_none())
        {
            self.next_id = None;
        }
        self.rebuild_shuffle();
        self.current()
    }

    /// Remove the item at `index`.
    ///
    /// Removing before the current track shifts the index; removing the current track selects
    /// the track that slid into its place (wrapping to 0 when it was last).
    pub fn remove(&mut self, index: usize) -> Option<Removed> {
        if index >= self.items.len() {
            return None;
        }
        let item = self.items.remove(index);
        let was_current = self.current_index == Some(index);
        if self.next_id.as_ref() == Some(&item.id) {
            self.next_id = None;
        }
        let next = self.next_id.as_deref().and_then(|id| self.index_of(id));
        self.current_index = match self.current_index {
            _ if self.items.is_empty() => None,
            Some(c) if index < c => Some(c - 1),
            Some(c) if index == c => next.or(Some(if c >= self.items.len() { 0 } else { c })),
            other => other,
        };
        if let Some(current) = self.current_index {
            self.select(current);
        }
        self.rebuild_shuffle();
        Some(Removed { item, was_current })
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.current_index = None;
        self.next_id = None;
        self.shuffle_order.clear();
        self.shuffle_pos = 0;
    }

    /// Advance to the next track.
    ///
    /// `auto_advance` is true when the previous track ended naturally: `Single` then repeats,
    /// and `Order` stops (returns `None`) at the end of the list.
    pub fn next_track(&mut self, auto_advance: bool) -> Option<&TrackItem> {
        if let Some(index) = self.next_id.as_deref().and_then(|id| self.index_of(id)) {
            self.select(index);
            self.rebuild_shuffle();
            return self.current();
        }
        let len = self.items.len();
        if len == 0 {
            return None;
        }
        let Some(cur) = self.current_index else {
            let first = if self.mode == PlayMode::Shuffle {
                self.shuffle_pos = 0;
                self.shuffle_order.first().copied().unwrap_or(0)
            } else {
                0
            };
            self.current_index = Some(first);
            return self.current();
        };
        let next = match self.mode {
            PlayMode::Single if auto_advance => cur,
            PlayMode::Order if !auto_advance && len == 1 => cur,
            PlayMode::Order => {
                if cur + 1 >= len {
                    return None;
                }
                cur + 1
            }
            PlayMode::Loop | PlayMode::Single => (cur + 1) % len,
            PlayMode::Shuffle => {
                if self.shuffle_pos + 1 >= self.shuffle_order.len() {
                    self.new_shuffle_cycle(Some(cur));
                } else {
                    self.shuffle_pos += 1;
                }
                self.shuffle_order[self.shuffle_pos]
            }
        };
        self.current_index = Some(next);
        self.current()
    }

    /// Go back one track (`Order` stops at the first track and returns `None`).
    pub fn prev_track(&mut self) -> Option<&TrackItem> {
        let len = self.items.len();
        if len == 0 {
            return None;
        }
        let Some(cur) = self.current_index else {
            return self.jump_to(len - 1);
        };
        let prev = match self.mode {
            PlayMode::Order => {
                if cur == 0 {
                    return None;
                }
                cur - 1
            }
            PlayMode::Loop | PlayMode::Single => (cur + len - 1) % len,
            PlayMode::Shuffle => {
                self.shuffle_pos = if self.shuffle_pos == 0 {
                    self.shuffle_order.len() - 1
                } else {
                    self.shuffle_pos - 1
                };
                self.shuffle_order[self.shuffle_pos]
            }
        };
        self.select(prev);
        self.current()
    }

    pub fn jump_to(&mut self, index: usize) -> Option<&TrackItem> {
        if index >= self.items.len() {
            return None;
        }
        self.select(index);
        if self.mode == PlayMode::Shuffle {
            if let Some(p) = self.shuffle_order.iter().position(|&i| i == index) {
                self.shuffle_pos = p;
            } else {
                self.rebuild_shuffle();
            }
        }
        self.current()
    }

    pub fn set_mode(&mut self, mode: PlayMode) {
        if mode != self.mode {
            self.mode = mode;
            if mode == PlayMode::Shuffle {
                self.rebuild_shuffle();
            }
        }
    }

    /// Cycle Loop -> Order -> Single -> Shuffle -> Loop.
    pub fn toggle_mode(&mut self) -> PlayMode {
        self.set_mode(self.mode.next());
        self.mode
    }

    /// The upcoming shuffle order starting at the current track (for diagnostics / UI).
    pub fn shuffle_order(&self) -> &[usize] {
        &self.shuffle_order
    }

    fn select(&mut self, index: usize) {
        self.current_index = Some(index);
        if self.next_id.as_ref() == Some(&self.items[index].id) {
            self.next_id = None;
        }
    }

    fn track_index(&self, track: &TrackItem) -> Option<usize> {
        self.index_of(&track.id).or_else(|| {
            let page = video_page(track)?;
            self.items
                .iter()
                .position(|queued| video_page(queued) == Some(page))
        })
    }

    fn block_at(&self, index: usize) -> Range<usize> {
        let Some(bvid) = video_bvid(&self.items[index]) else {
            return index..index + 1;
        };
        let start = self.items[..index]
            .iter()
            .rposition(|t| video_bvid(t) != Some(bvid));
        let end = self.items[index + 1..]
            .iter()
            .position(|t| video_bvid(t) != Some(bvid));
        start.map_or(0, |i| i + 1)..end.map_or(self.items.len(), |i| index + 1 + i)
    }

    fn after_current_block(&self) -> usize {
        self.current_index
            .map_or(0, |index| self.block_at(index).end)
    }

    fn upsert(&mut self, mut track: TrackItem, at: usize) -> usize {
        if let Some(index) = self.track_index(&track) {
            let queued = &mut self.items[index];
            // A list row may still have the placeholder CID after the queue has resolved it.
            if !matches!(track.source, TrackSource::BiliVideo { cid: 0, .. })
                || video_page(queued).is_none()
            {
                track.id.clone_from(&queued.id);
                *queued = track;
            }
            index
        } else {
            self.insert(track, at)
        }
    }

    fn insert(&mut self, track: TrackItem, at: usize) -> usize {
        let at = video_bvid(&track)
            .and_then(|bvid| self.items.iter().rposition(|t| video_bvid(t) == Some(bvid)))
            .map_or(at, |last| last + 1);
        self.items.insert(at, track);
        if let Some(current) = self.current_index.as_mut()
            && at <= *current
        {
            *current += 1;
        }
        at
    }

    // -- shuffle internals ----------------------------------------------------------------

    fn next_rand(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn fisher_yates(&mut self, v: &mut [usize]) {
        for i in (1..v.len()).rev() {
            let j = (self.next_rand() % (i as u64 + 1)) as usize;
            v.swap(i, j);
        }
    }

    /// New permutation with the current track first.
    fn rebuild_shuffle(&mut self) {
        let mut rest: Vec<usize> = (0..self.items.len())
            .filter(|&i| Some(i) != self.current_index)
            .collect();
        self.fisher_yates(&mut rest);
        self.shuffle_order.clear();
        self.shuffle_order.extend(self.current_index);
        self.shuffle_order.extend(rest);
        self.shuffle_pos = 0;
    }

    /// Insert newly appended indices at random spots in the not-yet-played part of the cycle.
    fn extend_shuffle(&mut self) {
        let known = self.shuffle_order.len();
        for idx in known..self.items.len() {
            let lo = (self.shuffle_pos + 1).min(self.shuffle_order.len());
            let span = (self.shuffle_order.len() - lo) as u64 + 1;
            let at = lo + (self.next_rand() % span) as usize;
            self.shuffle_order.insert(at, idx);
        }
    }

    /// Start a fresh cycle after exhausting the permutation, avoiding an immediate repeat.
    fn new_shuffle_cycle(&mut self, last: Option<usize>) {
        let mut order: Vec<usize> = (0..self.items.len()).collect();
        self.fisher_yates(&mut order);
        if order.len() > 1 && order.first().copied() == last {
            let j = 1 + (self.next_rand() % (order.len() as u64 - 1)) as usize;
            order.swap(0, j);
        }
        self.shuffle_order = order;
        self.shuffle_pos = 0;
    }
}

fn video_bvid(track: &TrackItem) -> Option<&str> {
    match &track.source {
        TrackSource::BiliVideo { bvid, .. } if !bvid.is_empty() => Some(bvid),
        _ => None,
    }
}

fn video_page(track: &TrackItem) -> Option<(&str, u64)> {
    match track.source {
        TrackSource::BiliVideo { cid, .. } if cid != 0 => Some((video_bvid(track)?, cid)),
        _ => None,
    }
}

fn grouped_tracks(tracks: impl IntoIterator<Item = TrackItem>) -> Vec<TrackItem> {
    let mut ids = HashSet::new();
    let mut pages = HashSet::new();
    let mut video_groups = HashMap::new();
    let mut groups: Vec<Vec<TrackItem>> = Vec::new();
    for track in tracks {
        if !ids.insert(track.id.clone())
            || video_page(&track).is_some_and(|(bvid, cid)| !pages.insert((bvid.to_owned(), cid)))
        {
            continue;
        }
        let group = video_bvid(&track)
            .map(|bvid| *video_groups.entry(bvid.to_owned()).or_insert(groups.len()))
            .unwrap_or(groups.len());
        if group == groups.len() {
            groups.push(Vec::new());
        }
        groups[group].push(track);
    }
    groups.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn t(id: &str) -> TrackItem {
        TrackItem {
            id: id.into(),
            title: id.to_uppercase(),
            artist: "a".into(),
            artist_mid: None,
            cover: String::new(),
            duration_secs: 1.0,
            source: TrackSource::BiliAudio { sid: 1 },
        }
    }

    fn q(ids: &[&str], start: usize, mode: PlayMode) -> PlayQueue {
        let mut q = PlayQueue::with_seed(42);
        q.set_mode(mode);
        q.set_queue(ids.iter().map(|i| t(i)).collect(), start);
        q
    }

    fn id(t: Option<&TrackItem>) -> Option<String> {
        t.map(|t| t.id.clone())
    }

    fn video(cid: u64) -> TrackItem {
        let mut track = t(&format!("BV1:{cid}"));
        track.source = TrackSource::BiliVideo {
            bvid: "BV1".into(),
            aid: 1,
            cid,
            part_title: None,
        };
        track
    }

    fn ids(q: &PlayQueue) -> Vec<&str> {
        q.items().iter().map(|track| track.id.as_str()).collect()
    }

    #[test]
    fn replace_deduplicates_and_preserves_requested_selection() {
        let mut q = PlayQueue::with_seed(1);
        q.set_queue(vec![t("a"), t("a"), t("b")], 1);
        assert_eq!(ids(&q), ["a", "b"]);
        assert_eq!(q.current().unwrap().id, "a");
        assert_eq!(q.append([t("b"), t("c"), t("c")]), 1);
        assert_eq!(ids(&q), ["a", "b", "c"]);
    }

    #[test]
    fn play_next_moves_the_whole_video_block_and_selects_requested_page() {
        let mut q = PlayQueue::with_seed(1);
        q.set_queue(vec![video(1), video(2), t("a"), t("b")], 2);
        q.insert_next(video(2));
        assert_eq!(ids(&q), ["a", "BV1:1", "BV1:2", "b"]);
        assert_eq!(q.current().unwrap().id, "a");
        assert_eq!(q.next_track(false).unwrap().id, "BV1:2");
    }

    #[test]
    fn play_next_is_consumed_by_every_route_that_selects_it() {
        for mode in [
            PlayMode::Loop,
            PlayMode::Order,
            PlayMode::Single,
            PlayMode::Shuffle,
        ] {
            let mut q = q(&["a", "b", "c"], 0, mode);
            q.insert_next(t("b"));
            q.insert_next(t("c"));
            assert_eq!(q.next_id(), Some("c"));
            let next_index = q.index_of("c").unwrap();
            let mut auto = q.clone();
            assert_eq!(auto.next_track(true).unwrap().id, "c");
            assert_eq!(auto.next_id(), None);
            let mut jumped = q.clone();
            assert_eq!(jumped.jump_to(next_index).unwrap().id, "c");
            assert_eq!(jumped.next_id(), None);
            let mut played = q.clone();
            assert_eq!(played.play_or_insert(t("c")).id, "c");
            assert_eq!(played.next_id(), None);
            q.remove(0);
            assert_eq!(q.current().unwrap().id, "c");
            assert_eq!(q.next_id(), None);
        }
        let mut q = q(&["a", "b", "c"], 0, PlayMode::Order);
        q.insert_next(t("b"));
        q.jump_to(2);
        assert_eq!(q.prev_track().unwrap().id, "b");
        assert_eq!(q.next_id(), None);
        q.set_next_id("missing");
        assert_eq!(q.next_id(), None);
        q.set_next_id("b");
        assert_eq!(q.next_id(), None);
    }

    #[test]
    fn manual_next_restarts_a_single_track_in_every_mode() {
        for mode in [
            PlayMode::Loop,
            PlayMode::Order,
            PlayMode::Single,
            PlayMode::Shuffle,
        ] {
            let mut q = q(&["a"], 0, mode);
            assert_eq!(q.next_track(false).unwrap().id, "a", "{mode:?}");
            assert_eq!(q.next_track(true).is_some(), mode != PlayMode::Order);
        }
    }

    #[test]
    fn restored_video_expands_in_place_and_preserves_queue_identity() {
        let mut q = PlayQueue::with_seed(1);
        q.set_queue(vec![t("a"), video(0), t("b"), video(2), video(1)], 1);
        q.set_next_id("BV1:2");
        assert!(q.expand_current_video("missing", vec![video(1)]).is_none());
        assert_eq!(
            q.expand_current_video("BV1:0", vec![video(1), video(2)])
                .unwrap()
                .id,
            "BV1:0"
        );
        assert_eq!(q.current().and_then(video_page), Some(("BV1", 1)));
        assert_eq!(ids(&q), ["a", "BV1:0", "BV1:2", "b"]);
        assert_eq!(q.next_id(), Some("BV1:2"));
        assert_eq!(q.play_or_insert(video(0)).id, "BV1:0");
        assert_eq!(q.play_or_insert(video(1)).id, "BV1:0");
        assert_eq!(q.append([video(1), video(2)]), 0);
        assert_eq!(q.next_track(false).unwrap().id, "BV1:2");
        assert_eq!(q.next_id(), None);
    }

    #[test]
    fn bounded_queue_state_machine() {
        type Key = (
            Vec<(String, Option<u64>)>,
            Option<usize>,
            Option<String>,
            u8,
            Vec<usize>,
            usize,
            u64,
        );
        let key = |q: &PlayQueue| -> Key {
            (
                q.items()
                    .iter()
                    .map(|t| (t.id.clone(), video_page(t).map(|(_, cid)| cid)))
                    .collect(),
                q.current_index,
                q.next_id.clone(),
                q.mode as u8,
                q.shuffle_order.clone(),
                q.shuffle_pos,
                q.rng,
            )
        };
        let initial = PlayQueue::with_seed(42);
        let mut seen = HashSet::from([key(&initial)]);
        let mut pending = VecDeque::from([(initial, Vec::new())]);
        let mut transitions = 0;
        while let Some((q, path)) = pending.pop_front() {
            if path.len() == 5 {
                continue;
            }
            for action in 0..25 {
                let mut next = q.clone();
                match action {
                    0 => next.clear(),
                    1 => {
                        next.set_queue(vec![video(0), t("a"), video(2), t("a"), t("b")], 3);
                    }
                    2 => {
                        next.set_queue(vec![t("b"), t("b"), video(1)], 1);
                    }
                    3 => {
                        next.append([video(2), t("a"), video(0), t("a")]);
                    }
                    4 => {
                        next.expand_current_video("BV1:0", vec![video(1), video(2)]);
                    }
                    5 => {
                        next.next_track(false);
                    }
                    6 => {
                        next.next_track(true);
                    }
                    7 => {
                        next.prev_track();
                    }
                    8..=10 => {
                        next.jump_to(action - 8);
                    }
                    11..=13 => {
                        next.remove(action - 11);
                    }
                    14..=17 => next.set_mode(
                        [
                            PlayMode::Loop,
                            PlayMode::Order,
                            PlayMode::Single,
                            PlayMode::Shuffle,
                        ][action - 14],
                    ),
                    18..=20 => {
                        next.play_or_insert([t("b"), video(0), video(1)][action - 18].clone());
                    }
                    21..=24 => {
                        next.insert_next([t("a"), t("b"), video(1), video(2)][action - 21].clone())
                    }
                    _ => unreachable!(),
                }
                let mut trace = path.clone();
                trace.push(action);
                let mut ids = HashSet::new();
                let mut pages = HashSet::new();
                let mut videos = HashSet::new();
                let mut prev_video = None;
                for track in next.items() {
                    assert!(ids.insert(track.id.as_str()), "{trace:?}: duplicate ID");
                    if let Some(page) = video_page(track) {
                        assert!(pages.insert(page), "{trace:?}: duplicate video page");
                    }
                    let bvid = video_bvid(track);
                    if bvid != prev_video
                        && let Some(bvid) = bvid
                    {
                        assert!(videos.insert(bvid), "{trace:?}: split video block");
                    }
                    prev_video = bvid;
                }
                if let Some(index) = next.current_index() {
                    assert!(index < next.len(), "{trace:?}: dangling current");
                    if next.mode() == PlayMode::Shuffle {
                        assert_eq!(next.shuffle_order()[next.shuffle_pos], index, "{trace:?}");
                    }
                }
                if let Some(id) = next.next_id() {
                    assert!(ids.contains(id), "{trace:?}: dangling next");
                    assert_ne!(Some(id), next.current().map(|t| t.id.as_str()), "{trace:?}");
                }
                let mut order = next.shuffle_order().to_vec();
                order.sort_unstable();
                assert_eq!(order, (0..next.len()).collect::<Vec<_>>(), "{trace:?}");
                transitions += 1;
                if seen.insert(key(&next)) {
                    pending.push_back((next, trace));
                }
            }
        }
        assert!(transitions > 10_000);
        eprintln!(
            "{transitions} transitions across {} queue states",
            seen.len()
        );
    }

    #[test]
    fn empty_queue_edges() {
        let mut q = PlayQueue::with_seed(1);
        for mode in [
            PlayMode::Loop,
            PlayMode::Order,
            PlayMode::Single,
            PlayMode::Shuffle,
        ] {
            q.set_mode(mode);
            assert!(q.current().is_none());
            assert!(q.next_track(true).is_none());
            assert!(q.next_track(false).is_none());
            assert!(q.prev_track().is_none());
            assert!(q.jump_to(0).is_none());
            assert!(q.remove(0).is_none());
        }
        assert!(q.set_queue(vec![], 3).is_none());
        q.clear();
        assert!(q.is_empty());
    }

    #[test]
    fn order_mode_stops_at_ends() {
        let mut q = q(&["a", "b", "c"], 0, PlayMode::Order);
        assert_eq!(id(q.next_track(true)), Some("b".into()));
        assert_eq!(id(q.next_track(false)), Some("c".into()));
        assert_eq!(id(q.next_track(true)), None);
        assert_eq!(q.current_index(), Some(2), "end of list keeps current");
        assert_eq!(id(q.prev_track()), Some("b".into()));
        assert_eq!(id(q.prev_track()), Some("a".into()));
        assert_eq!(id(q.prev_track()), None);
    }

    #[test]
    fn loop_mode_wraps() {
        let mut q = q(&["a", "b", "c"], 2, PlayMode::Loop);
        assert_eq!(id(q.next_track(true)), Some("a".into()));
        assert_eq!(id(q.prev_track()), Some("c".into()));
        assert_eq!(id(q.next_track(false)), Some("a".into()));
    }

    #[test]
    fn single_mode_repeats_on_auto_but_moves_on_manual() {
        let mut q = q(&["a", "b"], 0, PlayMode::Single);
        assert_eq!(id(q.next_track(true)), Some("a".into()));
        assert_eq!(id(q.next_track(true)), Some("a".into()));
        assert_eq!(id(q.next_track(false)), Some("b".into()));
        assert_eq!(id(q.next_track(false)), Some("a".into()));
        assert_eq!(id(q.prev_track()), Some("b".into()));
    }

    #[test]
    fn shuffle_cycles_without_repeats_and_is_deterministic() {
        let ids: Vec<String> = (0..10).map(|i| format!("t{i}")).collect();
        let refs: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
        let mut a = q(&refs, 3, PlayMode::Shuffle);
        let mut b = q(&refs, 3, PlayMode::Shuffle);
        let mut seen = HashSet::new();
        seen.insert(a.current_index().unwrap());
        for _ in 0..9 {
            let ia = a.next_track(true).map(|t| t.id.clone());
            let ib = b.next_track(true).map(|t| t.id.clone());
            assert_eq!(ia, ib, "same seed => same order");
            assert!(
                seen.insert(a.current_index().unwrap()),
                "no repeats in a cycle"
            );
        }
        assert_eq!(seen.len(), 10);
        // Next cycle starts without repeating the last track back-to-back.
        let last = a.current_index();
        a.next_track(true);
        assert_ne!(a.current_index(), last);
        // prev walks back through history.
        let cur = a.current_index();
        a.next_track(false);
        a.prev_track();
        assert_eq!(a.current_index(), cur);
    }

    #[test]
    fn shuffle_append_and_single_item() {
        let mut q = q(&["only"], 0, PlayMode::Shuffle);
        assert_eq!(id(q.next_track(true)), Some("only".into()));
        assert_eq!(id(q.prev_track()), Some("only".into()));
        assert_eq!(q.append([t("x"), t("y"), t("only")]), 2);
        let mut seen = HashSet::new();
        for _ in 0..3 {
            seen.insert(q.next_track(true).unwrap().id.clone());
        }
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn remove_before_current_after_and_current() {
        let mut q = q(&["a", "b", "c", "d"], 2, PlayMode::Loop);
        // after current
        let r = q.remove(3).unwrap();
        assert_eq!((r.item.id.as_str(), r.was_current), ("d", false));
        assert_eq!(id(q.current()), Some("c".into()));
        // before current
        let r = q.remove(0).unwrap();
        assert!(!r.was_current);
        assert_eq!(q.current_index(), Some(1));
        assert_eq!(id(q.current()), Some("c".into()));
        // current (last) => wraps to first
        let r = q.remove(1).unwrap();
        assert!(r.was_current);
        assert_eq!(id(q.current()), Some("b".into()));
        // current in the middle => next slides in
        let mut q2 = q_mid();
        let r = q2.remove(1).unwrap();
        assert!(r.was_current);
        assert_eq!(id(q2.current()), Some("c".into()));
        // remove the last remaining
        let r = q.remove(0).unwrap();
        assert!(r.was_current);
        assert!(q.current().is_none() && q.is_empty());
        assert!(q.remove(0).is_none());
    }

    fn q_mid() -> PlayQueue {
        q(&["a", "b", "c"], 1, PlayMode::Order)
    }

    #[test]
    fn play_or_insert_and_jump() {
        let mut q = q(&["a", "b"], 0, PlayMode::Order);
        assert_eq!(q.play_or_insert(t("z")).id, "z");
        assert_eq!(q.current_index(), Some(1));
        assert_eq!(
            q.items().iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["a", "z", "b"]
        );
        assert_eq!(q.play_or_insert(t("b")).id, "b");
        assert_eq!(q.len(), 3);
        assert_eq!(id(q.jump_to(0)), Some("a".into()));
        assert!(q.jump_to(9).is_none());
        let mut empty = PlayQueue::with_seed(7);
        assert_eq!(empty.play_or_insert(t("x")).id, "x");
        assert_eq!(empty.current_index(), Some(0));
    }

    #[test]
    fn toggle_mode_cycles() {
        let mut q = PlayQueue::with_seed(3);
        assert_eq!(q.mode(), PlayMode::Loop);
        assert_eq!(q.toggle_mode(), PlayMode::Order);
        assert_eq!(q.toggle_mode(), PlayMode::Single);
        assert_eq!(q.toggle_mode(), PlayMode::Shuffle);
        assert_eq!(q.toggle_mode(), PlayMode::Loop);
    }

    #[test]
    fn insert_next_places_after_current_and_moves_existing() {
        let mut q = q(&["a", "b", "c"], 0, PlayMode::Order);
        q.insert_next(t("x"));
        assert_eq!(
            q.items().iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["a", "x", "b", "c"]
        );
        assert_eq!(q.current_index(), Some(0));

        // Moving an existing later item to next preserves current_index.
        q.insert_next(t("c"));
        assert_eq!(
            q.items().iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["a", "c", "x", "b"]
        );
        assert_eq!(q.current_index(), Some(0));

        // Moving an existing earlier item shifts current_index properly.
        q.jump_to(2); // "x"
        q.insert_next(t("a"));
        assert_eq!(
            q.items().iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["c", "x", "a", "b"]
        );
        assert_eq!(id(q.current()), Some("x".into()));
    }
}
