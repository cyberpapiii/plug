//! The client registry as the app sees it, pinned in `testdata/clients.json`.
//!
//! The daemon names a client by its slug; the app shows that slug's name and
//! icon. `PlugApp/PlugAppTests/ClientIdentityTests.swift` holds the app's table
//! to the same file. Rerun with `PLUG_REGENERATE_GOLDENS=1` after a registry
//! change, and change the app to match.

use plug_core::clients::ClientTarget;
use plug_core::test_helpers::check_golden;

#[derive(serde::Serialize)]
struct Entry {
    slug: &'static str,
    name: &'static str,
    aliases: &'static [&'static str],
    listed: bool,
}

#[test]
fn the_client_golden_is_the_registry() {
    let entries: Vec<Entry> = ClientTarget::all()
        .map(|target| {
            let info = target.info();
            Entry {
                slug: info.slug,
                name: info.name,
                aliases: info.aliases,
                listed: info.listed,
            }
        })
        .collect();
    check_golden("clients.json", &entries);
}
