# ADR 0028: Trigram patterns, int8 embeddings, and learning-preserving updates

Status: accepted (1.0.0)

## Context

Three pressures met at 1.0.0:

1. Personal patterns were bigram-only, and the ghost confidence gate discarded
   them entirely when the global model was unsure. Repeated user phrases —
   the strongest personal signal — had no path to the surface.
2. The shipped next-word containers stored `emb.weight` as f32: 205 MB of
   each ~325 MB file, and the whole file was read into RAM at startup for both
   languages.
3. Updates had to be provably non-destructive: a user who has typed for two
   months must not lose `learning.bin`, `words.bin` or settings on upgrade.

## Decisions

### Trigram patterns in Smriti (snapshot schema v2)

- `LearningSnapshot` gains a `trigrams` table keyed by
  `(language, first, second, third)` with the same count/last-used shape as
  bigrams. The field is `#[serde(default)]`, and `from_snapshot` accepts
  schema 1 (empty trigram table) as well as 2. `snapshot()` writes 2.
  Upgrading therefore migrates in place; nothing is dropped.
- Events are unchanged. The two-word chain is reconstructed on the learning
  thread from consecutive observations (`Inner::recent`, memory-only), so no
  event schema change and no caller changes were needed.
- Scoring adds `0.6 * trigram_score` to the existing context term;
  `pattern_count` (bigram + 2×trigram) drives the ghost boost, and the ghost
  gate falls back to repeated personal patterns (count ≥ 2) when the global
  model's top probability is below threshold.
- `SmritiConfig` gains `max_trigrams` (default 200,000) with a serde default
  so older serialized configs still load.

### Int8 embeddings in OKNM containers

- `export-nextword-model.py --quantize-embed int8` stores `emb.weight` as
  per-row int8 with an f32 scale per vocabulary row, exactly like the output
  and encoder matrices. The package-size win is large (326 MB → 174 MB
  Bangla, 323 MB → 171 MB English) because the embedding table dominates.
- The runtime's `encode()` dequantizes per row when `emb.weight.scale` is
  present and reads f32 otherwise, so old containers keep working.
- Measured on 400 seeded random contexts per language against the previous
  f32-embedding containers: top-1 agreement 99.2 % (Bangla) / 100 % (English),
  top-5 overlap 4.97/5, max logit delta ≤ 0.10. Golden vectors are generated
  from the dequantized weights, so the Rust parity test checks the shipped
  bytes, not the pre-quantization ones.

### Lazy, file-mapped model loading

- Each language's model loads on its own thread on first use
  (`Models::ensure`), file-mapped read-only on Windows
  (`okkhor_win::map_file_readonly`). Untouched pages stay on disk; a missing
  or corrupt file still falls back to the bigram prior.

### Updates preserve user data by construction

- All user-owned state lives under `%LOCALAPPDATA%\Okkhor`
  (`settings.json`, `data\learning.bin`, `data\words.bin`,
  `data\models\`), independent of the program folder. The installer writes
  only the program folder plus the two model files; the in-app updater
  downloads to `updates\`, verifies SHA-256 against the release checksums,
  shuts the daemon down cleanly (flushing learning), runs the installer, and
  never touches the data home.
- A schema change still requires a migration path (serde default + accepting
  the previous version, as with v1 → v2 above); "reject and start over" is
  not an acceptable upgrade story.

## Consequences

- Downloads shrink below the original 180–220 MB-per-model target without a
  retrain.
- Idle memory no longer includes both full model files.
- Personal phrases learned after 1.0.0 are stronger ghost evidence than
  single bigrams, and survive every future upgrade that follows the migration
  rule.
