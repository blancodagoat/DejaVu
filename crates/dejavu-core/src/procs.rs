//! Exclude-pid choice (`ReplayBuffer.FindExcludePid`).

/// The pid to exclude from loopback: the first configured name with any running
/// process, and within it the earliest-started one (the root of the tree, which
/// covers the children that actually render voice audio). `procs` is
/// `(pid, name without .exe, start time)`. 0 when nothing matches.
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
