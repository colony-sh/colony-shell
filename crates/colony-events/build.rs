//! Packs the list of this checkout's files into the daemon, which judges by it what the factory
//! changes in a copy of Colony.

fn main() {
    colony_graft::embed(colony_graft::Embed::List);
}
