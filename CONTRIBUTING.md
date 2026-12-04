# Contributing

Bug reports and pull requests are welcome.

- Build: `cargo build --release` (Windows 10 2004+ / Windows 11, Rust stable).
- Keep it light. The whole point of this project is a tiny memory and CPU footprint, so please
  avoid adding dependencies or background work unless there is a good reason. If a change affects
  memory use, mention the before/after numbers in the PR.
- UI text is written in Japanese in the code and translated through `src/lang_table.rs`
  (one row per string, one column per language). To add or fix a translation, edit that table.
  A missing entry just falls back to Japanese.
- Please test on a real game or a video, not only on the desktop. Capture bugs tend to show up there.
