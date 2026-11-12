//! Exclude-pid choice (`ReplayBuffer.FindExcludePid`) and process trees.

use crate::apps::app_key;

/// The pid to exclude from loopback: the first configured name with any running
/// process, and within it the earliest-started one (the root of the tree, which
/// covers the children that actually render voice audio). `procs` is
/// `(pid, name without .exe, start time)`. 0 when nothing matches.
///
/// 1.x parity only (`native::find_exclude_pid` and the `config.rs` tests of the
/// exclude order). 2.0 plans track 1 from `trees_of` through
/// `audio_route::plan_track_one`; nothing that records may call this.
#[doc(hidden)]
pub fn pick_exclude_pid(names: &[String], procs: &[(u32, String, Option<u64>)]) -> u32 {
    for name in names {
        // (pid, start) of the oldest so far. As in 1.4, the first candidate is taken
        // without reading its start; a comparison with an unreadable start is skipped.
        let mut oldest: Option<(u32, Option<u64>)> = None;
        for (pid, proc_name, start) in procs {
            if !proc_name.eq_ignore_ascii_case(name) {
                continue;
            }
            match oldest {
                None => oldest = Some((*pid, *start)),
                Some((_, Some(old))) if start.is_some_and(|s| s < old) => {
                    oldest = Some((*pid, *start))
                }
                _ => {}
            }
        }
        if let Some((pid, _)) = oldest {
            return pid;
        }
    }
    0
}

/// Every pid that belongs to an excluded app: each process named like one of `names`
/// (any case) and all of their descendants, from `(pid, parent pid, name)` rows. Used
/// to find the output devices where Discord has audio sessions.
pub fn excluded_tree(names: &[String], procs: &[(u32, u32, String)]) -> Vec<u32> {
    let tree: Vec<u32> = procs
        .iter()
        .filter(|(_, _, n)| names.iter().any(|x| x.eq_ignore_ascii_case(n)))
        .map(|p| p.0)
        .collect();
    with_descendants(tree, procs)
}

/// `root` and all of its descendants: the tree process loopback includes for the
/// captured app. `root` alone when it is not in `procs`.
pub fn pid_tree(root: u32, procs: &[(u32, u32, String)]) -> Vec<u32> {
    with_descendants(vec![root], procs)
}

/// The running trees of every process whose key (`apps::app_key`, any spelling on
/// either side) is one of `keys`, from `(pid, parent pid, name)` rows: `(root, root and
/// its descendants)`. A root is a named process with no named ancestor (the oldest of
/// its tree, as `excluded_tree` and `pid_tree` build them); a named process left out
/// by a parent cycle roots its own tree, so every named process is in a tree. Pid 0
/// (the idle process) is never a root, and a parent link to it is a dead parent.
pub fn trees_of(keys: &[String], procs: &[(u32, u32, String)]) -> Vec<(u32, Vec<u32>)> {
    let keys: Vec<String> = keys.iter().filter_map(|k| app_key(k)).collect();
    let mut named: Vec<u32> = Vec::new();
    for (pid, _, name) in procs {
        if *pid != 0 && !named.contains(pid) && app_key(name).is_some_and(|k| keys.contains(&k)) {
            named.push(*pid);
        }
    }
    let mut out: Vec<(u32, Vec<u32>)> = Vec::new();
    for pid in &named {
        if !has_named_ancestor(*pid, &named, procs) {
            out.push((*pid, pid_tree(*pid, procs)));
        }
    }
    for pid in &named {
        if !out.iter().any(|(_, t)| t.contains(pid)) {
            out.push((*pid, pid_tree(*pid, procs)));
        }
    }
    out
}

/// Whether any strict ancestor of `pid` (over every row of a pid) is in `named`.
fn has_named_ancestor(pid: u32, named: &[u32], procs: &[(u32, u32, String)]) -> bool {
    let mut seen = vec![pid];
    let mut i = 0;
    while i < seen.len() {
        let cur = seen[i];
        for (p, parent, _) in procs {
            if *p != cur || *parent == 0 || seen.contains(parent) {
                continue;
            }
            if named.contains(parent) {
                return true;
            }
            if procs.iter().any(|r| r.0 == *parent) {
                seen.push(*parent);
            }
        }
        i += 1;
    }
    false
}

fn with_descendants(mut tree: Vec<u32>, procs: &[(u32, u32, String)]) -> Vec<u32> {
    // Grow by parent links until nothing new joins; a pid is its own parent for 0/4.
    loop {
        let before = tree.len();
        for (pid, parent, _) in procs {
            if pid != parent && tree.contains(parent) && !tree.contains(pid) {
                tree.push(*pid);
            }
        }
        if tree.len() == before {
            return tree;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_tree_takes_named_processes_and_their_children() {
        let rows: Vec<(u32, u32, String)> = vec![
            (10, 1, "Discord".into()),
            (11, 10, "Discord".into()),
            (12, 11, "voice_helper".into()),
            (20, 1, "game".into()),
            (21, 20, "Discord".into()),
            (4, 4, "System".into()),
        ];
        let mut t = excluded_tree(&["discord".to_string()], &rows);
        t.sort();
        assert_eq!(t, [10, 11, 12, 21]);
        assert!(excluded_tree(&[], &rows).is_empty());
    }

    #[test]
    fn pid_tree_takes_the_root_and_its_children() {
        let rows: Vec<(u32, u32, String)> = vec![
            (20, 1, "game".into()),
            (22, 20, "crashpad".into()),
            (23, 22, "helper".into()),
            (30, 1, "other".into()),
        ];
        let mut t = pid_tree(20, &rows);
        t.sort();
        assert_eq!(t, [20, 22, 23]);
        assert_eq!(pid_tree(99, &rows), [99]);
    }

    fn rows(v: &[(u32, u32, &str)]) -> Vec<(u32, u32, String)> {
        v.iter().map(|(p, q, n)| (*p, *q, n.to_string())).collect()
    }

    #[test]
    fn trees_of_roots_at_the_top_named_process() {
        let r = rows(&[
            (10, 1, "Discord"),
            (11, 10, "Discord"),
            (12, 11, "helper"),
            (13, 12, "discord"),
            (30, 1, "Vesktop"),
            (40, 1, "game"),
            (41, 40, "DiscordPTB"),
        ]);
        let keys = [
            "DISCORD.exe".to_string(),
            "vesktop".into(),
            "discordptb".into(),
        ];
        let t: Vec<(u32, Vec<u32>)> = trees_of(&keys, &r)
            .into_iter()
            .map(|(root, mut p)| {
                p.sort();
                (root, p)
            })
            .collect();
        assert_eq!(
            t,
            [(10, vec![10, 11, 12, 13]), (30, vec![30]), (41, vec![41])]
        );
        assert!(trees_of(&[], &r).is_empty());
    }

    #[test]
    fn trees_of_survives_cycles_pid_zero_and_repeats() {
        // A two-row cycle of named processes still gives one tree.
        let r = rows(&[(10, 11, "Discord"), (11, 10, "Discord"), (12, 11, "x")]);
        let t = trees_of(&["discord".to_string()], &r);
        assert_eq!(t.len(), 1);
        let mut p = t[0].1.clone();
        p.sort();
        assert_eq!(p, [10, 11, 12]);
        // Pid 0 is never a root; a self-parent row is a root of its own.
        let r = rows(&[(0, 0, "Discord"), (10, 10, "Discord"), (11, 0, "Discord")]);
        let roots: Vec<u32> = trees_of(&["discord".to_string()], &r)
            .iter()
            .map(|t| t.0)
            .collect();
        assert_eq!(roots, [10, 11]);
        // A pid listed twice is one tree.
        let r = rows(&[(10, 1, "Discord"), (10, 5, "Discord")]);
        assert_eq!(trees_of(&["discord".to_string()], &r).len(), 1);
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn p(pid: u32, name: &str, start: Option<u64>) -> (u32, String, Option<u64>) {
        (pid, name.into(), start)
    }

    #[test]
    fn first_name_with_a_process_wins_then_earliest_start() {
        let procs = [
            p(5, "vesktop", Some(1)),
            p(9, "Discord", Some(50)),
            p(7, "discord", Some(10)),
        ];
        assert_eq!(pick_exclude_pid(&s(&["Discord", "Vesktop"]), &procs), 7);
    }

    #[test]
    fn first_candidate_accepted_without_start() {
        let procs = [p(3, "Discord", None), p(4, "Discord", Some(1))];
        assert_eq!(pick_exclude_pid(&s(&["Discord"]), &procs), 3);
    }

    #[test]
    fn later_candidate_without_start_is_skipped() {
        let procs = [p(3, "Discord", Some(5)), p(4, "Discord", None)];
        assert_eq!(pick_exclude_pid(&s(&["Discord"]), &procs), 3);
    }

    #[test]
    fn no_match_is_zero() {
        assert_eq!(pick_exclude_pid(&s(&["Discord"]), &[]), 0);
        assert_eq!(
            pick_exclude_pid(&s(&["Discord"]), &[p(1, "steam", Some(1))]),
            0
        );
        assert_eq!(pick_exclude_pid(&[], &[p(1, "steam", Some(1))]), 0);
    }
}
