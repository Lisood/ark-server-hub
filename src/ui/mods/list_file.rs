use crate::config::Server;
use crate::mods::MARKS;
use std::collections::HashSet;

/// A server's mods as Export list saves them.
pub(super) fn saved_list(server: &Server) -> Vec<serde_json::Value> {
    let disabled: HashSet<u64> = server.disabled_mods.iter().copied().collect();
    let passive: HashSet<u64> = server.passive_mods.iter().copied().collect();
    let dev: HashSet<u64> = server.dev_mods.iter().copied().collect();
    let sets = [&disabled, &passive, &dev];
    server
        .mods
        .iter()
        .map(|id| {
            let mut item = serde_json::json!({ "Id": id.to_string(), "Name": server.mod_name(*id) });
            for (mark, marked) in MARKS.iter().zip(sets) {
                if marked.contains(id) {
                    item[*mark] = true.into();
                }
            }
            item
        })
        .collect()
}
