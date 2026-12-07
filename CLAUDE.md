# Rules for AI coding agents

- All Markdown (`*.md`) files in this repository must be in English. Never add Turkish (or other
  non-English) `.md` files, and do not commit analysis or working-note reports.
- Commits are authored by the repository owner only. Never add `Co-Authored-By`, `Claude-Session`
  or "Generated with" trailers or footers to commits or pull request text.
- Before pushing: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`
  and `cargo test --workspace --locked` must pass.
