# Test fixtures

Small CSV/JSONL files used only by `cargo test`. User-facing market data belongs in `data/` (gitignored) after manual import.

`protocol/wire_v2.json` locks the external strategy JSON shape against serde output from
`athenas-pallas::strategy::protocol` (see `sdk_protocol_conformance`).
