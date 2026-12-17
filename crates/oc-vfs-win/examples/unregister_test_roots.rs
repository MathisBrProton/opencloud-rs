//! Unregisters the given sync root ids (e.g. test cloud folders left by an interrupted run).
fn main() {
    for id in std::env::args().skip(1) {
        println!("{id}: {:?}", oc_vfs_win::unregister_sync_root_by_id(&id));
    }
}
