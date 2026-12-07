## Summary

<!-- What does this change and why? Link related issues. -->

## Checklist

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings`
- [ ] `cargo test --workspace --locked`
- [ ] `node --check apps/studio/public/app.js` (if the UI changed)
- [ ] Docs / `CHANGELOG.md` updated (user-visible changes)
- [ ] No secrets, tokens or personal paths added (CI runs gitleaks)

## Security impact

<!-- Does this touch auth, command execution, paths, network, or stored data? Describe, or write "none". -->
