# satty-pin development

- This project is a narrow fork of Satty v0.23.0 for image pins on niri.
- Preserve upstream annotation, text/IME, undo, and export behavior.
- Keep compositor integration and pin interactions under `src/pin/`.
- Write comments and documentation in English. Use Conventional Commits.
- Do not commit or publish without explicit authorization.
- Read `CONTRIBUTING.md` and `AI_POLICY.md`. Do not post automated issues or pull requests to upstream.
- Run `cargo fmt --check`, `cargo test --all-features --all-targets`, and `cargo clippy --all-features --all-targets -- -D warnings`.
- Validate real niri behavior separately: pure tests do not prove window dragging, double-click closing, IME focus, toolbar following, or compositor resize behavior.
