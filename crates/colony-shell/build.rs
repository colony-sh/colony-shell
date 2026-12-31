//! Packs the source of this checkout into the `colony` binary, for the `graft` builtin.

fn main() {
    colony_graft::embed(colony_graft::Embed::Source);
}
