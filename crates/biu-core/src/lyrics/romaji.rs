use crate::bili::{USER_AGENT, allowlist_redirect_policy};
use crate::{LyricLine, ProxySettings};
use anyhow::{Context, Result, bail, ensure};
use futures::StreamExt;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use url::Url;

const DICT_URL: &str =
    "https://github.com/daac-tools/vibrato/releases/download/v0.5.0/ipadic-mecab-2_7_0.tar.xz";
const ARCHIVE_SHA256: &str = "4764f983b7c3a9e1cb6a5ee945e00558efd812980e0dad61224f63ee3b0475d9";
const DICT_ZST_SHA256: &str = "82a6da70bb4a17be70f20ff44f650f9ad1d2b0b4fcb2f39c17fc797f92d0ab75";
const DICT_ENTRY_SUFFIX: &str = "system.dic.zst";
const MAX_ARCHIVE_BYTES: usize = 16 * 1024 * 1024;
const MAX_DICT_BYTES: usize = 16 * 1024 * 1024;
const DOWNLOAD_RETRY_COOLDOWN: Duration = Duration::from_secs(60);

static TOKENIZER: RwLock<Option<Arc<vibrato::Tokenizer>>> = RwLock::new(None);
static LOAD_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static LAST_DOWNLOAD_FAILURE: Mutex<Option<Instant>> = Mutex::new(None);

pub(super) fn contains_kana(text: &str) -> bool {
    text.chars()
        .any(|ch| matches!(ch, 'ぁ'..='ゖ' | 'ァ'..='ヶ'))
}

pub(crate) fn contains_kanji(text: &str) -> bool {
    text.chars().any(is_kanji_char)
}

fn is_kanji_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3005}'
    )
}

pub fn is_japanese_lyrics(lines: &[LyricLine]) -> bool {
    lines.iter().any(|line| contains_kana(&line.text))
}

pub fn is_romaji_dict_loaded() -> bool {
    TOKENIZER.read().ok().is_some_and(|guard| guard.is_some())
}

pub fn romaji_dict_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join("romaji")
        .join("ipadic-mecab-2_7_0")
        .join("system.dic.zst")
}

fn loaded_tokenizer() -> Option<Arc<vibrato::Tokenizer>> {
    TOKENIZER.read().ok().and_then(|guard| guard.clone())
}

pub fn lyrics_need_romaji_dict(lines: &[LyricLine]) -> bool {
    if !is_japanese_lyrics(lines) {
        return false;
    }
    lines.iter().any(|line| {
        let missing_or_broken =
            line.romaji.is_none() || line.romaji.as_deref().is_some_and(contains_kanji);
        missing_or_broken && contains_kanji(&line.text)
    })
}

/// Populate romaji for Japanese lyric lines.
///
/// - Lines with valid existing romaji (no leftover kanji) are preserved untouched.
/// - Stale/broken romaji lines containing kanji (e.g. from older caches) are cleared and regenerated.
/// - When the morphological dictionary is loaded, kanji + kana are converted with word spacing and
///   particle reading fixes (`は` -> `wa`, `へ` -> `e`, `を` -> `o`).
/// - When the dictionary is not yet loaded, pure-kana lines are converted while kanji lines are
///   left empty rather than emitting mixed kanji+romaji output.
///
/// Returns `true` if any kanji lines still need the dictionary to be loaded/downloaded.
pub fn populate_romaji(lines: &mut [LyricLine]) -> bool {
    if !is_japanese_lyrics(lines) {
        return false;
    }
    let tokenizer = loaded_tokenizer();
    let mut needs_dict = false;
    for line in lines {
        if line.romaji.as_deref().is_some_and(contains_kanji) {
            line.romaji = None;
        }
        if line.romaji.is_some() {
            continue;
        }
        if !contains_kana(&line.text) && !contains_kanji(&line.text) {
            continue;
        }
        if let Some(tok) = tokenizer.as_deref() {
            let roma = tokenize_to_romaji(tok, &line.text);
            if !roma.is_empty() && roma != line.text {
                line.romaji = Some(roma);
            }
        } else if contains_kanji(&line.text) {
            needs_dict = true;
        } else {
            let roma = kana_to_romaji(&line.text);
            if !roma.is_empty() && roma != line.text {
                line.romaji = Some(roma);
            }
        }
    }
    needs_dict
}

/// Ensure the IPADIC Vibrato dictionary is loaded into memory, downloading and verifying it
/// on demand into `<data_dir>/romaji/ipadic-mecab-2_7_0/system.dic.zst` if not present.
///
/// Returns `Ok(true)` when the tokenizer is ready for use, or `Ok(false)` if skipped due to
/// a recent download failure cooldown.
pub async fn ensure_romaji_dict(data_dir: PathBuf, proxy: Option<ProxySettings>) -> Result<bool> {
    if is_romaji_dict_loaded() {
        return Ok(true);
    }

    let lock = LOAD_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;

    if is_romaji_dict_loaded() {
        return Ok(true);
    }

    let dict_path = romaji_dict_path(&data_dir);
    if dict_path.is_file() {
        let path_clone = dict_path.clone();
        match tokio::task::spawn_blocking(move || load_verified_dict_file(&path_clone)).await {
            Ok(Ok(tokenizer)) => {
                set_loaded_tokenizer(tokenizer);
                return Ok(true);
            }
            Ok(Err(err)) => {
                log::warn!(
                    "Cached romaji dictionary at {} is invalid ({err}); removing and re-downloading",
                    dict_path.display()
                );
                let _ = fs::remove_file(&dict_path);
            }
            Err(err) => return Err(err).context("romaji dictionary loader task panicked"),
        }
    }

    if let Ok(guard) = LAST_DOWNLOAD_FAILURE.lock()
        && let Some(failed_at) = *guard
        && failed_at.elapsed() < DOWNLOAD_RETRY_COOLDOWN
    {
        return Ok(false);
    }

    let download_result = async {
        let archive_bytes = download_dict_archive(proxy.as_ref()).await?;
        let path_clone = dict_path.clone();
        tokio::task::spawn_blocking(move || -> Result<vibrato::Tokenizer> {
            let zst_bytes = extract_dict_from_tar_xz(&archive_bytes)?;
            let tokenizer = load_tokenizer_from_zst_bytes(&zst_bytes)?;
            write_atomic(&path_clone, &zst_bytes)?;
            Ok(tokenizer)
        })
        .await
        .context("romaji dictionary extraction task panicked")?
    }
    .await;

    match download_result {
        Ok(tokenizer) => {
            if let Ok(mut guard) = LAST_DOWNLOAD_FAILURE.lock() {
                *guard = None;
            }
            set_loaded_tokenizer(tokenizer);
            log::info!("Romaji IPADIC dictionary ready at {}", dict_path.display());
            Ok(true)
        }
        Err(err) => {
            if let Ok(mut guard) = LAST_DOWNLOAD_FAILURE.lock() {
                *guard = Some(Instant::now());
            }
            Err(err)
        }
    }
}

fn set_loaded_tokenizer(tokenizer: vibrato::Tokenizer) {
    if let Ok(mut guard) = TOKENIZER.write() {
        *guard = Some(Arc::new(tokenizer));
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn load_verified_dict_file(path: &Path) -> Result<vibrato::Tokenizer> {
    let meta = fs::metadata(path).context("read romaji dictionary metadata")?;
    ensure!(
        meta.len() as usize <= MAX_DICT_BYTES,
        "romaji dictionary exceeds maximum allowed size"
    );
    let zst_bytes = fs::read(path).context("read cached romaji dictionary")?;
    let actual_sha = sha256_hex(&zst_bytes);
    ensure!(
        actual_sha == DICT_ZST_SHA256,
        "romaji dictionary SHA-256 mismatch (expected {DICT_ZST_SHA256}, got {actual_sha})"
    );
    load_tokenizer_from_zst_bytes(&zst_bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("romaji dictionary path has no parent directory")?;
    fs::create_dir_all(parent).context("create romaji dictionary directory")?;
    let tmp_name = format!(
        ".system.dic.zst.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    );
    let tmp_path = parent.join(tmp_name);
    fs::write(&tmp_path, bytes).context("write temporary romaji dictionary")?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).context("persist romaji dictionary atomically");
    }
    Ok(())
}

fn is_dict_download_url_allowed(url: &Url) -> bool {
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    host == "github.com" || host.ends_with(".githubusercontent.com")
}

fn build_download_client(proxy: Option<&ProxySettings>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .redirect(allowlist_redirect_policy(is_dict_download_url_allowed));

    if let Some(p) = proxy {
        let p_type = p.proxy_type.trim().to_ascii_lowercase();
        if matches!(p_type.as_str(), "http" | "socks4" | "socks5")
            && let (Some(host), Some(port)) = (p.host.as_deref(), p.port)
        {
            let host = host.trim();
            if !host.is_empty() && port > 0 && url::Host::parse(host).is_ok() {
                let scheme = match p_type.as_str() {
                    "http" => "http",
                    "socks4" => "socks4",
                    _ => "socks5",
                };
                let proxy_url = format!("{scheme}://{host}:{port}");
                let mut req_proxy = reqwest::Proxy::all(&proxy_url)?;
                if let Some(user) = p.username.as_deref().filter(|u| !u.is_empty()) {
                    let pass = p.password.as_deref().unwrap_or("");
                    req_proxy = req_proxy.basic_auth(user, pass);
                }
                builder = builder.proxy(req_proxy);
            }
        }
    }

    builder
        .build()
        .context("build romaji dictionary HTTP client")
}

async fn download_dict_archive(proxy: Option<&ProxySettings>) -> Result<Vec<u8>> {
    let client = build_download_client(proxy)?;
    let response = client
        .get(DICT_URL)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("download romaji dictionary archive")?
        .error_for_status()
        .map_err(reqwest::Error::without_url)
        .context("romaji dictionary download HTTP error")?;

    if let Some(len) = response.content_length() {
        ensure!(
            len as usize <= MAX_ARCHIVE_BYTES,
            "romaji dictionary archive too large ({len} bytes)"
        );
    }

    let mut bytes = Vec::with_capacity(
        response
            .content_length()
            .map_or(8 * 1024 * 1024, |n| (n as usize).min(MAX_ARCHIVE_BYTES)),
    );
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .map_err(reqwest::Error::without_url)
            .context("read romaji dictionary stream")?;
        ensure!(
            bytes.len() + chunk.len() <= MAX_ARCHIVE_BYTES,
            "romaji dictionary archive exceeded {MAX_ARCHIVE_BYTES} byte limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn extract_dict_from_tar_xz(archive_bytes: &[u8]) -> Result<Vec<u8>> {
    let actual_sha = sha256_hex(archive_bytes);
    ensure!(
        actual_sha == ARCHIVE_SHA256,
        "romaji archive SHA-256 mismatch (expected {ARCHIVE_SHA256}, got {actual_sha})"
    );

    let xz = lzma_rust2::XzReader::new(Cursor::new(archive_bytes), false);
    let mut archive = tar::Archive::new(xz);
    let entries = archive.entries().context("read romaji tar archive")?;
    for entry in entries {
        let entry = entry.context("read romaji tar entry")?;
        let path = entry.path().context("read romaji tar entry path")?;
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == DICT_ENTRY_SUFFIX)
        {
            let mut zst_bytes = Vec::with_capacity((entry.size() as usize).min(MAX_DICT_BYTES));
            entry
                .take((MAX_DICT_BYTES + 1) as u64)
                .read_to_end(&mut zst_bytes)
                .context("extract system.dic.zst from tar archive")?;
            ensure!(
                zst_bytes.len() <= MAX_DICT_BYTES,
                "extracted system.dic.zst exceeds size limit"
            );
            let zst_sha = sha256_hex(&zst_bytes);
            ensure!(
                zst_sha == DICT_ZST_SHA256,
                "extracted system.dic.zst SHA-256 mismatch (expected {DICT_ZST_SHA256}, got {zst_sha})"
            );
            return Ok(zst_bytes);
        }
    }
    bail!("system.dic.zst not found inside romaji dictionary archive");
}

fn load_tokenizer_from_zst_bytes(zst_bytes: &[u8]) -> Result<vibrato::Tokenizer> {
    let decoder = ruzstd::decoding::StreamingDecoder::new(Cursor::new(zst_bytes))
        .map_err(|err| anyhow::anyhow!("init zstd decoder for romaji dictionary: {err}"))?;
    let dict = vibrato::Dictionary::read(decoder)
        .context("parse Vibrato dictionary from system.dic.zst")?;
    Ok(vibrato::Tokenizer::new(dict))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkKind {
    Kana,
    Ascii,
    OpenPunct,
    ClosePunct,
    OtherPunct,
}

fn is_opening_punct(s: &str) -> bool {
    matches!(
        s,
        "(" | "[" | "{" | "「" | "『" | "（" | "【" | "《" | "〈" | "“" | "‘"
    )
}

fn is_closing_punct(s: &str) -> bool {
    matches!(
        s,
        ")" | "]"
            | "}"
            | ","
            | "."
            | "!"
            | "?"
            | ";"
            | ":"
            | "、"
            | "。"
            | "！"
            | "？"
            | "」"
            | "』"
            | "）"
            | "】"
            | "》"
            | "〉"
            | "”"
            | "’"
            | "…"
            | "・"
            | "〜"
            | "～"
    )
}

fn starts_with_small_kana_or_prolong(s: &str) -> bool {
    matches!(
        s.chars().next(),
        Some(
            'ぁ' | 'ぃ'
                | 'ぅ'
                | 'ぇ'
                | 'ぉ'
                | 'ゃ'
                | 'ゅ'
                | 'ょ'
                | 'っ'
                | 'ゎ'
                | 'ァ'
                | 'ィ'
                | 'ゥ'
                | 'ェ'
                | 'ォ'
                | 'ャ'
                | 'ュ'
                | 'ョ'
                | 'ッ'
                | 'ヮ'
                | 'ー'
        )
    )
}

fn ends_with_sokuon(s: &str) -> bool {
    matches!(s.chars().last(), Some('っ' | 'ッ'))
}

fn should_attach_to_prev(
    prev_pos1: &str,
    prev_kana: &str,
    pos1: &str,
    pos2: &str,
    surface: &str,
    reading: &str,
) -> bool {
    if ends_with_sokuon(prev_kana) || starts_with_small_kana_or_prolong(reading) {
        return true;
    }
    if prev_pos1 == "接頭詞" {
        return true;
    }
    if pos1 == "動詞" && pos2 == "接尾" {
        return true;
    }
    if pos1 == "助動詞" {
        if matches!(prev_pos1, "動詞" | "形容詞" | "助動詞") {
            return true;
        }
        if matches!(
            surface,
            "ない" | "ぬ" | "ん" | "た" | "ます" | "れる" | "られる" | "せる" | "させる" | "たい"
        ) {
            return true;
        }
    }
    if pos1 == "助詞"
        && pos2 == "接続助詞"
        && matches!(prev_pos1, "動詞" | "形容詞" | "助動詞")
        && matches!(surface, "て" | "で" | "ちゃ" | "じゃ" | "ば" | "ながら")
    {
        return true;
    }
    if pos1 == "名詞"
        && pos2 == "接尾"
        && matches!(prev_pos1, "名詞" | "接頭詞")
        && matches!(surface, "ら" | "達" | "たち" | "中" | "さ" | "み" | "め")
    {
        return true;
    }
    false
}

/// Tokenize Japanese text with Vibrato (IPADIC) and render Hepburn romaji with
/// natural word spacing and particle pronunciation fixes.
pub(crate) fn tokenize_to_romaji(tokenizer: &vibrato::Tokenizer, text: &str) -> String {
    let mut worker = tokenizer.new_worker();
    worker.reset_sentence(text);
    worker.tokenize();

    let mut out = String::with_capacity(text.len() * 2);
    let mut pending_kana = String::new();
    let mut pending_kana_leading_space = false;
    let mut prev_pos1 = String::new();
    let mut last_kind: Option<ChunkKind> = None;
    let mut saw_space = false;

    let flush_kana = |out: &mut String,
                      pending_kana: &mut String,
                      pending_kana_leading_space: &mut bool,
                      last_kind: &mut Option<ChunkKind>| {
        if pending_kana.is_empty() {
            return;
        }
        let roma = kana_to_romaji(pending_kana);
        pending_kana.clear();
        let had_space = *pending_kana_leading_space;
        *pending_kana_leading_space = false;
        if roma.is_empty() {
            return;
        }
        if !out.is_empty()
            && (had_space
                || matches!(
                    *last_kind,
                    Some(
                        ChunkKind::Kana
                            | ChunkKind::Ascii
                            | ChunkKind::ClosePunct
                            | ChunkKind::OtherPunct
                    )
                ))
            && !out.ends_with(' ')
        {
            out.push(' ');
        }
        out.push_str(&roma);
        *last_kind = Some(ChunkKind::Kana);
    };

    for token in worker.token_iter() {
        let surface = token.surface();
        if surface.trim().is_empty() {
            flush_kana(
                &mut out,
                &mut pending_kana,
                &mut pending_kana_leading_space,
                &mut last_kind,
            );
            prev_pos1.clear();
            saw_space = true;
            continue;
        }

        let feature = token.feature();
        let mut fields = feature.split(',');
        let pos1 = fields.next().unwrap_or("");
        let pos2 = fields.next().unwrap_or("");
        let reading = fields.nth(5).filter(|s| !s.is_empty() && *s != "*");
        let pronunciation = fields.next().filter(|s| !s.is_empty() && *s != "*");

        if pos1 == "記号" && pos2 == "空白" {
            flush_kana(
                &mut out,
                &mut pending_kana,
                &mut pending_kana_leading_space,
                &mut last_kind,
            );
            prev_pos1.clear();
            saw_space = true;
            continue;
        }

        if is_opening_punct(surface) {
            flush_kana(
                &mut out,
                &mut pending_kana,
                &mut pending_kana_leading_space,
                &mut last_kind,
            );
            if !out.is_empty() && !out.ends_with(' ') && last_kind != Some(ChunkKind::OpenPunct) {
                out.push(' ');
            }
            out.push_str(surface);
            last_kind = Some(ChunkKind::OpenPunct);
            prev_pos1.clear();
            saw_space = false;
            continue;
        }

        if is_closing_punct(surface) {
            flush_kana(
                &mut out,
                &mut pending_kana,
                &mut pending_kana_leading_space,
                &mut last_kind,
            );
            out.push_str(surface);
            last_kind = Some(ChunkKind::ClosePunct);
            prev_pos1.clear();
            saw_space = false;
            continue;
        }

        if pos1 == "記号" && !contains_kana(surface) && !contains_kanji(surface) {
            flush_kana(
                &mut out,
                &mut pending_kana,
                &mut pending_kana_leading_space,
                &mut last_kind,
            );
            if !out.is_empty() && saw_space && !out.ends_with(' ') {
                out.push(' ');
            }
            out.push_str(surface);
            last_kind = Some(ChunkKind::OtherPunct);
            prev_pos1.clear();
            saw_space = false;
            continue;
        }

        if surface.is_ascii() {
            flush_kana(
                &mut out,
                &mut pending_kana,
                &mut pending_kana_leading_space,
                &mut last_kind,
            );
            let need_space = !out.is_empty()
                && !out.ends_with(' ')
                && (saw_space
                    || matches!(last_kind, Some(ChunkKind::Kana | ChunkKind::ClosePunct)));
            if need_space {
                out.push(' ');
            }
            out.push_str(surface);
            last_kind = Some(ChunkKind::Ascii);
            prev_pos1.clear();
            saw_space = false;
            continue;
        }

        let selected = if pos1 == "助詞" {
            match surface {
                "は" => "ワ",
                "へ" => "エ",
                "を" => "オ",
                _ => reading.or(pronunciation).unwrap_or(surface),
            }
        } else if pos1 == "感動詞"
            && surface.ends_with('は')
            && pronunciation.is_some_and(|p| p.ends_with('ワ'))
        {
            pronunciation.unwrap()
        } else {
            reading.unwrap_or(surface)
        };

        let attach = !pending_kana.is_empty()
            && !saw_space
            && should_attach_to_prev(&prev_pos1, &pending_kana, pos1, pos2, surface, selected);

        if attach {
            pending_kana.push_str(selected);
        } else {
            flush_kana(
                &mut out,
                &mut pending_kana,
                &mut pending_kana_leading_space,
                &mut last_kind,
            );
            pending_kana_leading_space = saw_space;
            pending_kana.push_str(selected);
        }
        saw_space = false;
        prev_pos1.clear();
        prev_pos1.push_str(pos1);
    }

    flush_kana(
        &mut out,
        &mut pending_kana,
        &mut pending_kana_leading_space,
        &mut last_kind,
    );
    out.trim().to_owned()
}

fn hiragana(ch: char) -> char {
    if ('ァ'..='ヶ').contains(&ch) {
        char::from_u32(ch as u32 - 0x60).unwrap()
    } else {
        ch
    }
}

fn kana(ch: char) -> Option<&'static str> {
    const SYLLABLES: &[&str] = &[
        "a", "a", "i", "i", "u", "u", "e", "e", "o", "o", "ka", "ga", "ki", "gi", "ku", "gu", "ke",
        "ge", "ko", "go", "sa", "za", "shi", "ji", "su", "zu", "se", "ze", "so", "zo", "ta", "da",
        "chi", "ji", "", "tsu", "zu", "te", "de", "to", "do", "na", "ni", "nu", "ne", "no", "ha",
        "ba", "pa", "hi", "bi", "pi", "fu", "bu", "pu", "he", "be", "pe", "ho", "bo", "po", "ma",
        "mi", "mu", "me", "mo", "ya", "ya", "yu", "yu", "yo", "yo", "ra", "ri", "ru", "re", "ro",
        "wa", "wa", "i", "e", "o", "n", "vu", "ka", "ke",
    ];
    let index = (ch as u32).checked_sub('ぁ' as u32)?;
    SYLLABLES.get(index as usize).copied()
}

fn pair(first: char, second: char) -> Option<(&'static str, char)> {
    let vowel = match second {
        'ゃ' | 'ぁ' | 'ゎ' => 'a',
        'ぃ' => 'i',
        'ゅ' | 'ぅ' => 'u',
        'ぇ' => 'e',
        'ょ' | 'ぉ' => 'o',
        _ => return None,
    };
    let yoon = matches!(second, 'ゃ' | 'ゅ' | 'ょ');
    let stem = match (first, second) {
        ('き', _) if yoon => "ky",
        ('ぎ', _) if yoon => "gy",
        ('し', _) if yoon || second == 'ぇ' => "sh",
        ('じ' | 'ぢ', _) if yoon || second == 'ぇ' => "j",
        ('ち', _) if yoon || second == 'ぇ' => "ch",
        ('に', _) if yoon => "ny",
        ('ひ', _) if yoon => "hy",
        ('び', _) if yoon => "by",
        ('ぴ', _) if yoon => "py",
        ('み', _) if yoon => "my",
        ('り', _) if yoon => "ry",
        ('ふ', 'ゅ') => "fy",
        ('ふ', 'ぁ' | 'ぃ' | 'ぇ' | 'ぉ') => "f",
        ('ゔ', 'ゅ') => "vy",
        ('ゔ', 'ぁ' | 'ぃ' | 'ぇ' | 'ぉ') => "v",
        ('て', 'ぃ') => "t",
        ('て', 'ゅ') => "ty",
        ('で', 'ぃ') => "d",
        ('で', 'ゅ') => "dy",
        ('と', 'ぅ') => "t",
        ('ど', 'ぅ') => "d",
        ('つ', 'ぁ' | 'ぃ' | 'ぇ' | 'ぉ') => "ts",
        ('す', 'ぃ') => "s",
        ('ず', 'ぃ') => "z",
        ('う', 'ぃ' | 'ぇ' | 'ぉ') => "w",
        ('い', 'ぇ') => "y",
        ('く', 'ぁ' | 'ぃ' | 'ぇ' | 'ぉ' | 'ゎ') => "kw",
        ('ぐ', 'ぁ' | 'ぃ' | 'ぇ' | 'ぉ' | 'ゎ') => "gw",
        _ => return None,
    };
    Some((stem, vowel))
}

/// Convert kana to Hepburn romaji. Other text, including kanji, passes through unchanged.
pub fn kana_to_romaji(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut geminate = false;
    let mut last_vowel = None;
    while let Some(raw) = chars.next() {
        let ch = hiragana(raw);
        let next = chars.peek().copied().map(hiragana);
        match ch {
            'っ' => {
                if geminate {
                    output.push_str("tsu");
                }
                geminate = true;
                continue;
            }
            'ー' => {
                if let Some(vowel) = last_vowel {
                    output.push(vowel);
                } else {
                    output.push(raw);
                }
                continue;
            }
            'ん' => {
                if geminate {
                    output.push_str("tsu");
                    geminate = false;
                }
                let onset = next
                    .and_then(kana)
                    .and_then(|syllable| syllable.chars().next());
                output.push_str(match onset {
                    Some('b' | 'm' | 'p') => "m",
                    Some('a' | 'e' | 'i' | 'o' | 'u' | 'y') => "n'",
                    _ => "n",
                });
                last_vowel = None;
                continue;
            }
            _ => {}
        }
        let combined = next.and_then(|next| pair(ch, next));
        let (syllable, vowel) = if let Some((stem, vowel)) = combined {
            chars.next();
            (Some(stem), Some(vowel))
        } else {
            (kana(ch), None)
        };
        if let Some(syllable) = syllable {
            if geminate {
                match syllable.chars().next() {
                    Some('c') => output.push('t'),
                    Some('a' | 'e' | 'i' | 'o' | 'u') | None => output.push_str("tsu"),
                    Some(consonant) => output.push(consonant),
                }
            }
            output.push_str(syllable);
            if let Some(vowel) = vowel {
                output.push(vowel);
            }
            last_vowel = vowel
                .or_else(|| syllable.chars().last())
                .filter(|ch| "aeiou".contains(*ch));
        } else {
            if geminate {
                output.push_str("tsu");
            }
            output.push(raw);
            last_vowel = None;
        }
        geminate = false;
    }
    if geminate {
        output.push_str("tsu");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_gemination_yoon_long_vowels_and_syllabic_n() {
        assert_eq!(
            kana_to_romaji("がっこう、マッチ、しゃしん"),
            "gakkou、matchi、shashin"
        );
        assert_eq!(
            kana_to_romaji("スーパー ティー しんぶん しんよう"),
            "suupaa tii shimbun shin'you"
        );
        assert_eq!(
            kana_to_romaji("きゃりー ちゃん んあ 漢字"),
            "kyarii chan n'a 漢字"
        );
    }

    #[test]
    fn suppresses_mixed_kanji_romaji_when_dict_not_loaded_and_cleans_stale_cache() {
        let mut lines = vec![
            LyricLine {
                text: "こんな僕でも ここにいる 叫ぶよ".into(),
                romaji: Some("konna僕demo kokoniiru 叫buyo".into()),
                ..LyricLine::default()
            },
            LyricLine {
                text: "ここにいる".into(),
                romaji: None,
                ..LyricLine::default()
            },
            LyricLine {
                text: "迷い星のうた".into(),
                romaji: Some("mayoi hoshi no uta".into()),
                ..LyricLine::default()
            },
        ];

        let needs_dict = populate_romaji(&mut lines);
        if is_romaji_dict_loaded() {
            assert!(!needs_dict);
            assert!(
                lines[0]
                    .romaji
                    .as_deref()
                    .is_some_and(|r| !contains_kanji(r))
            );
        } else {
            assert!(needs_dict);
            assert_eq!(lines[0].romaji, None);
            assert_eq!(lines[1].romaji.as_deref(), Some("kokoniiru"));
        }
        // Valid server romaji without kanji is always preserved untouched.
        assert_eq!(lines[2].romaji.as_deref(), Some("mayoi hoshi no uta"));
    }

    #[test]
    fn chinese_lyrics_never_trigger_japanese_romaji() {
        let mut lines = vec![
            LyricLine {
                text: "夜空中最亮的星".into(),
                ..LyricLine::default()
            },
            LyricLine {
                text: "能否听清".into(),
                ..LyricLine::default()
            },
        ];
        assert!(!is_japanese_lyrics(&lines));
        assert!(!lyrics_need_romaji_dict(&lines));
        assert!(!populate_romaji(&mut lines));
        assert!(lines.iter().all(|l| l.romaji.is_none()));
    }

    #[test]
    fn download_url_allowlist_accepts_github_and_rejects_untrusted_hosts() {
        assert!(is_dict_download_url_allowed(&Url::parse(DICT_URL).unwrap()));
        assert!(is_dict_download_url_allowed(
            &Url::parse(
                "https://objects.githubusercontent.com/github-production-release-asset/foo"
            )
            .unwrap()
        ));
        assert!(!is_dict_download_url_allowed(
            &Url::parse("http://github.com/daac-tools/vibrato").unwrap()
        ));
        assert!(!is_dict_download_url_allowed(
            &Url::parse("https://evil.example.com/system.dic.zst").unwrap()
        ));
    }

    #[test]
    #[ignore = "requires local ipadic-mecab-2_7_0.tar.xz via BIU_TEST_IPADIC_TAR_XZ or live network"]
    fn converts_real_japanese_lyrics_with_ipadic() -> Result<()> {
        let zst_bytes = if let Ok(path) = std::env::var("BIU_TEST_IPADIC_TAR_XZ") {
            let archive = fs::read(&path)?;
            extract_dict_from_tar_xz(&archive)?
        } else {
            let dir = tempfile::tempdir()?;
            let rt = tokio::runtime::Runtime::new()?;
            let ready = rt.block_on(ensure_romaji_dict(dir.path().to_path_buf(), None))?;
            assert!(ready);
            fs::read(romaji_dict_path(dir.path()))?
        };

        let started = Instant::now();
        let tokenizer = load_tokenizer_from_zst_bytes(&zst_bytes)?;
        let load_ms = started.elapsed().as_millis();
        eprintln!("IPADIC load time: {load_ms} ms");

        let cases = [
            "隙間をちょっと埋めるなら",
            "こんな僕でも ここにいる 叫ぶよ",
            "迷い星のうた",
            "問われることは何故か",
            "将来のことばかり",
            "目の前にいる僕の 今はおざなりで",
            "華やぎに馴染めない",
            "この心を無視して",
            "輝かしい明日を 推奨しないでくれ",
            "言って 待って 思った 叫んで",
            "こんにちは、Baby Love!",
            "真っ暗な夜空へ",
        ];

        for line in cases {
            let roma = tokenize_to_romaji(&tokenizer, line);
            eprintln!("  {line}  =>  {roma}");
            assert!(
                !contains_kanji(&roma),
                "kanji leaked into romaji for `{line}`: `{roma}`"
            );
            assert!(
                !contains_kana(&roma),
                "kana leaked into romaji for `{line}`: `{roma}`"
            );
        }

        // Verify key linguistic invariants
        let q = tokenize_to_romaji(&tokenizer, "問われることは何故か");
        assert!(q.contains("wa"), "particle は should be wa, got: {q}");
        assert!(
            q.contains("towareru"),
            "verb+suffix should attach cleanly, got: {q}"
        );
        let m = tokenize_to_romaji(&tokenizer, "目の前にいる僕の 今はおざなりで");
        assert!(m.contains("ima wa"), "particle は should be wa, got: {m}");
        let s = tokenize_to_romaji(&tokenizer, "言って 待って 思った 叫んで");
        assert_eq!(s, "itte matte omotta sakende");
        let k = tokenize_to_romaji(&tokenizer, "こんにちは、Baby Love!");
        assert!(k.starts_with("konnichiwa"), "got: {k}");
        assert!(k.contains("Baby Love!"), "got: {k}");
        let d = tokenize_to_romaji(&tokenizer, "真っ暗な夜空へ");
        assert!(d.contains("makkura"), "got: {d}");
        assert!(d.ends_with(" e"), "particle へ should be e, got: {d}");

        Ok(())
    }
}
