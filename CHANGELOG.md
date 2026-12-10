# Changelog

## 0.1.4 - 2026-12-10
- Skip permission resolution when anvil rename input contains no color codes, reduce hot-path allocations, and shrink release WASM binary and stack size.

## 0.1.3 - 2026-12-10
- Fix UTF-8 char-boundary panic when `#` or `&#` is followed by multi-byte characters in anvil renames.
- Avoid rewriting empty anvil renames when `italics: remove` is configured, preserving vanilla name resets.
- Add unit tests covering multi-byte UTF-8 inputs, `&x&R&R&G&G&B&B` hex codes, `&r` resets, and empty renames.
