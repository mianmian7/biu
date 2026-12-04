# Biu

原生 Rust + GPUI 哔哩哔哩音乐播放器（支持 macOS / Windows / Linux）。

## Workspace

- `crates/biu-core` — B 站 API、SmartLyrics / Auto-Lyrics、下载、媒体/图片缓存、数据存储（兼容 `com.biu.wood3n`）、自动更新器
- `crates/biu-audio` — 音频解码、流式播放、频谱、播放队列与系统媒体键
- `crates/biu-gpui` — GPUI 桌面界面（主窗口、全屏/桌面歌词、迷你播放器）

## 开发与校验

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo run -p biu-gpui --bin biu
```

## 许可

[MIT](./LICENSE)
