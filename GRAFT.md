# Changing your copy of Colony

This is for people and agents who change a copy that `graft eject` wrote. The copy is yours: a git repository with a history of its own.

## What you may change

`GRAFT.toml` lists the open paths. Today they are:

- `crates/colony-ui-core/src/builtins/`: the pieces of the prompt and the sidebar, one file each.
- `crates/colony-ui-core/src/registry.rs`: the list of the prompt's pieces, and which of them the prompt shows.
- `changes/`: a place to write down what you changed and why.

Everything else is protected. You can still edit it, because the files are yours, but then `graft check` refuses the copy, and it can no longer take fixes from Colony's maker.

## Adding a piece to the prompt

1. Copy the piece nearest to what you want, such as `duration.rs`, to a new file in `builtins/`, and change it. A piece has an `id` and a `render`; `render` runs each time the prompt is drawn, so keep it fast and cache what is slow.
2. Name it in `builtins/mod.rs`, and register it in `registry.rs`.
3. Add its `id` to `PROMPT_LEFT` or `PROMPT_RIGHT`, also in `registry.rs`.

Prefer a new file to an edit of one that is there: a fix from the maker then has less to collide with.

## Checking and building

```bash
colony -c 'graft check .'            # only the open parts differ
colony -c 'graft check . --build'    # and it builds, and its tests pass
```

Run them with the Colony you have installed, never with the one you just built: the copy must not be what judges the copy.

`--build` runs the copy's code on your machine with your rights. Read a change that you did not make before you do that.

## Licence

A copy is under the licence of the original, MIT OR Apache-2.0. Keep `LICENSE-MIT` and `LICENSE-APACHE` in it.
