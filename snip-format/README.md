# snip-format

The snip-it snippet record and its TOML dialect — **types and validation only**.

This crate exists so more than one program can share one definition of a
snippet. It has exactly one dependency, `serde`, and it owns none of the
following:

- file I/O, atomic writes, or backups;
- a TOML parser (each consumer parses with its own `toml` version, which is what
  lets two programs a major apart share the type);
- ID repair, the library registry, the mutation gate, or the transaction
  journal;
- variable expansion: `<name>` and `<name=default>` are stored verbatim.

## Shape

`Snippets` is the pet-compatible container: a `[[snippets]]` array (also
accepted as `[[Snippets]]`) plus an optional top-level `folders` list.
`Snippet` carries `id`, `description`, `output`, `tag`, `command`, `folders`,
`favorite`, `created_at`, `updated_at`, `device_id` and `deleted`, with the pet
spellings of each field accepted on read. An unknown key is ignored, not fatal.
Serialization uses the lowercase, singular `tag` key and omits an empty tag or
folder list, matching what `snp` writes.

`Snippet::new` is the only behaviour: it rejects an empty or whitespace-only
command or description and stamps `created_at`/`updated_at`. It never mints an
`id`, because identity policy belongs to the store.

## Minimum supported Rust version

`rust-version = "1.89"`, `edition = "2021"`. Both are deliberately lower than
the snip-it workspace's own 1.94 / edition-2024 policy, because the first
consumer outside this workspace builds on 1.89. Raising either value is a
breaking change for that consumer.

## Publishing

The crate is publishable and must be published before the root package, since
`snip-it` depends on it by version and path. See `RELEASING.md`.
