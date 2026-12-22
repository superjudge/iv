use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::shoot::ShootCounts;
use crate::shoot::library::{DriveStatus, LibraryDriveState, ShootSummary};

/// Navigable target row inside the library sidebar (detected sources and tree nodes).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SidebarTarget {
    IngestSource(PathBuf),
    LibraryRoot(PathBuf),
    Directory { root_path: PathBuf, rel_dir: String },
    Shoot(PathBuf),
}

/// Render payload for a single visible row in the collapsible sidebar directory tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarRowKind {
    LibraryRoot {
        name: String,
        root_path: PathBuf,
        status: DriveStatus,
        shoot_count: usize,
        expanded: bool,
    },
    Directory {
        root_path: PathBuf,
        rel_dir: String,
        name: String,
        offline: bool,
        shoot_count: usize,
        expanded: bool,
    },
    Shoot {
        root_path: PathBuf,
        drive_name: String,
        rel_path: String,
        abs_path: PathBuf,
        label: String,
        counts: ShootCounts,
        offline: bool,
    },
}

/// One flattened visible row produced from the configured **Library Roots** and expanded state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarTreeRow {
    pub target: SidebarTarget,
    pub parent: Option<SidebarTarget>,
    pub depth: usize,
    pub kind: SidebarRowKind,
}

/// A ranked match returned by [`fuzzy_match_shoots`] across online and offline **Library Roots**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyShootMatch {
    pub drive_name: String,
    pub root_path: PathBuf,
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub counts: ShootCounts,
    pub offline: bool,
    pub score: i32,
}

#[derive(Default)]
struct DirNode<'a> {
    subdirs: BTreeMap<String, DirNode<'a>>,
    shoots: Vec<(String, &'a ShootSummary)>,
    total_shoots: usize,
}

fn split_rel_segments(rel_path: &str) -> Vec<&str> {
    rel_path
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect()
}

fn insert_shoot<'a>(root: &mut DirNode<'a>, shoot: &'a ShootSummary) {
    let segs = split_rel_segments(&shoot.rel_path);
    root.total_shoots += 1;
    if segs.is_empty() {
        root.shoots.push((".".to_string(), shoot));
        return;
    }
    let mut cur = root;
    for dir_seg in &segs[..segs.len() - 1] {
        cur = cur.subdirs.entry((*dir_seg).to_string()).or_default();
        cur.total_shoots += 1;
    }
    let leaf_label = segs[segs.len() - 1].to_string();
    cur.shoots.push((leaf_label, shoot));
}

#[allow(clippy::too_many_arguments)]
fn emit_dir_children(
    node: &DirNode<'_>,
    drive_name: &str,
    root_path: &Path,
    offline: bool,
    prefix: &str,
    parent: &SidebarTarget,
    depth: usize,
    expanded: &HashSet<SidebarTarget>,
    out: &mut Vec<SidebarTreeRow>,
) {
    for (dir_name, child) in &node.subdirs {
        let rel_dir = if prefix.is_empty() {
            dir_name.clone()
        } else {
            format!("{prefix}/{dir_name}")
        };
        let target = SidebarTarget::Directory {
            root_path: root_path.to_path_buf(),
            rel_dir: rel_dir.clone(),
        };
        let is_expanded = expanded.contains(&target);
        out.push(SidebarTreeRow {
            target: target.clone(),
            parent: Some(parent.clone()),
            depth,
            kind: SidebarRowKind::Directory {
                root_path: root_path.to_path_buf(),
                rel_dir: rel_dir.clone(),
                name: dir_name.clone(),
                offline,
                shoot_count: child.total_shoots,
                expanded: is_expanded,
            },
        });
        if is_expanded {
            emit_dir_children(
                child,
                drive_name,
                root_path,
                offline,
                &rel_dir,
                &target,
                depth + 1,
                expanded,
                out,
            );
        }
    }

    let mut shoots = node.shoots.clone();
    shoots.sort_by(|(la, sa), (lb, sb)| la.cmp(lb).then_with(|| sa.rel_path.cmp(&sb.rel_path)));
    for (label, shoot) in shoots {
        out.push(SidebarTreeRow {
            target: SidebarTarget::Shoot(shoot.abs_path.clone()),
            parent: Some(parent.clone()),
            depth,
            kind: SidebarRowKind::Shoot {
                root_path: root_path.to_path_buf(),
                drive_name: drive_name.to_string(),
                rel_path: shoot.rel_path.clone(),
                abs_path: shoot.abs_path.clone(),
                label,
                counts: shoot.counts,
                offline,
            },
        });
    }
}

/// Flattens `drives` into visible tree rows according to the set of `expanded` node targets.
pub fn build_visible_sidebar_rows(
    drives: &[LibraryDriveState],
    expanded: &HashSet<SidebarTarget>,
) -> Vec<SidebarTreeRow> {
    let mut out = Vec::new();
    for drive in drives {
        let root_target = SidebarTarget::LibraryRoot(drive.root_path.clone());
        let is_expanded = expanded.contains(&root_target);
        let offline = drive.status == DriveStatus::Offline;
        out.push(SidebarTreeRow {
            target: root_target.clone(),
            parent: None,
            depth: 0,
            kind: SidebarRowKind::LibraryRoot {
                name: drive.name.clone(),
                root_path: drive.root_path.clone(),
                status: drive.status,
                shoot_count: drive.shoots.len(),
                expanded: is_expanded,
            },
        });

        if !is_expanded || drive.shoots.is_empty() {
            continue;
        }

        let mut root_node = DirNode::default();
        for shoot in &drive.shoots {
            insert_shoot(&mut root_node, shoot);
        }

        emit_dir_children(
            &root_node,
            &drive.name,
            &drive.root_path,
            offline,
            "",
            &root_target,
            1,
            expanded,
            &mut out,
        );
    }
    out
}

/// Returns all ancestor tree targets (`LibraryRoot`, then intermediate `Directory` nodes)
/// that must be expanded to reveal the shoot at `abs_path`.
pub fn shoot_ancestor_targets(drives: &[LibraryDriveState], abs_path: &Path) -> Vec<SidebarTarget> {
    for drive in drives {
        if let Some(shoot) = drive.shoots.iter().find(|s| s.abs_path == abs_path) {
            let mut ancestors = vec![SidebarTarget::LibraryRoot(drive.root_path.clone())];
            let segs = split_rel_segments(&shoot.rel_path);
            if segs.len() > 1 {
                let mut rel = String::new();
                for dir_seg in &segs[..segs.len() - 1] {
                    if !rel.is_empty() {
                        rel.push('/');
                    }
                    rel.push_str(dir_seg);
                    ancestors.push(SidebarTarget::Directory {
                        root_path: drive.root_path.clone(),
                        rel_dir: rel.clone(),
                    });
                }
            }
            return ancestors;
        }
    }
    Vec::new()
}

fn is_word_boundary(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || matches!(bytes[idx - 1], b'/' | b'-' | b'_' | b' ')
}

fn score_token(token: &str, candidate: &str) -> Option<i32> {
    if token.is_empty() {
        return Some(0);
    }
    let cand_bytes = candidate.as_bytes();
    let tok_bytes = token.as_bytes();

    // Prefer contiguous substring matches, with boundary and start-of-string bonuses.
    let mut best_sub: Option<i32> = None;
    let mut search_from = 0usize;
    while let Some(rel_pos) = candidate[search_from..].find(token) {
        let pos = search_from + rel_pos;
        let mut s = 100 + (tok_bytes.len() as i32) * 8;
        if pos == 0 {
            s += 30;
        } else if is_word_boundary(cand_bytes, pos) {
            s += 25;
        }
        // Prefer matches closer to the end (shoot name) slightly less penalty than far away.
        s -= (pos as i32).min(40);
        best_sub = Some(best_sub.map_or(s, |prev| prev.max(s)));
        let step = candidate[pos..].chars().next().map_or(1, char::len_utf8);
        search_from = pos + step;
    }
    if best_sub.is_some() {
        return best_sub;
    }

    // Fallback: ordered subsequence match scoring consecutive runs and word boundaries.
    let tok_chars: Vec<char> = token.chars().collect();
    let cand_chars: Vec<(usize, char)> = candidate.char_indices().collect();
    let mut ti = 0usize;
    let mut score = 0i32;
    let mut prev_ci: Option<usize> = None;
    let mut consecutive = 0i32;

    for (ci, (byte_pos, ch)) in cand_chars.iter().enumerate() {
        if ti < tok_chars.len() && *ch == tok_chars[ti] {
            score += 10;
            if is_word_boundary(cand_bytes, *byte_pos) {
                score += 12;
            }
            if let Some(p) = prev_ci {
                if ci == p + 1 {
                    consecutive += 1;
                    score += 8 * consecutive;
                } else {
                    consecutive = 0;
                    score -= ((ci - p - 1) as i32).min(15);
                }
            }
            prev_ci = Some(ci);
            ti += 1;
        }
    }

    (ti == tok_chars.len()).then_some(score)
}

/// Scores a case-insensitive multi-token fuzzy query against a candidate path string.
/// Returns `None` if any whitespace-separated token fails to match.
pub fn fuzzy_match_score(query: &str, candidate: &str) -> Option<i32> {
    let q_lower = query.trim().to_ascii_lowercase();
    if q_lower.is_empty() {
        return Some(0);
    }
    let c_lower = candidate.to_ascii_lowercase();
    let mut total = 0i32;
    for token in q_lower.split_whitespace() {
        total += score_token(token, &c_lower)?;
    }
    Some(total)
}

/// Ranks shoots across both online and offline **Library Roots** matching `query`.
pub fn fuzzy_match_shoots(drives: &[LibraryDriveState], query: &str) -> Vec<FuzzyShootMatch> {
    let is_empty = query.trim().is_empty();
    let mut matches = Vec::new();

    for drive in drives {
        let offline = drive.status == DriveStatus::Offline;
        for shoot in &drive.shoots {
            let score = if is_empty {
                Some(0)
            } else {
                let candidate = format!("{}/{}", drive.name, shoot.rel_path);
                fuzzy_match_score(query, &candidate)
            };
            if let Some(score) = score {
                matches.push(FuzzyShootMatch {
                    drive_name: drive.name.clone(),
                    root_path: drive.root_path.clone(),
                    rel_path: shoot.rel_path.clone(),
                    abs_path: shoot.abs_path.clone(),
                    counts: shoot.counts,
                    offline,
                    score,
                });
            }
        }
    }

    if !is_empty {
        matches.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.offline.cmp(&b.offline))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.drive_name.cmp(&b.drive_name))
        });
    }

    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shoot(root: &str, rel: &str, unhandled: usize, kept: usize) -> ShootSummary {
        ShootSummary {
            rel_path: rel.to_string(),
            abs_path: PathBuf::from(root).join(rel),
            counts: ShootCounts {
                total: unhandled + kept,
                unhandled,
                kept,
                rejected: 0,
                trashed: 0,
            },
        }
    }

    fn sample_drives() -> Vec<LibraryDriveState> {
        vec![
            LibraryDriveState {
                name: "Main".into(),
                root_path: PathBuf::from("/lib"),
                status: DriveStatus::Online,
                shoots: vec![
                    shoot("/lib", ".", 1, 0),
                    shoot("/lib", "2020/2020-05-01", 2, 1),
                    shoot("/lib", "2026", 3, 0),
                    shoot("/lib", "2026/2026-12-22-lofoten", 5, 4),
                    shoot("/lib", "2026/jobs/2026-12-23-portrait", 0, 10),
                ],
            },
            LibraryDriveState {
                name: "Archive2019".into(),
                root_path: PathBuf::from("/archive2019"),
                status: DriveStatus::Offline,
                shoots: vec![shoot("/archive2019", "2019/2019-08-01-alps", 0, 12)],
            },
        ]
    }

    #[test]
    fn build_tree_handles_hierarchy_nested_shoot_dot_rel_and_offline_collapse() {
        let drives = sample_drives();
        let mut expanded = HashSet::new();
        expanded.insert(SidebarTarget::LibraryRoot(PathBuf::from("/lib")));

        // Online root expanded one level, offline root collapsed.
        let rows = build_visible_sidebar_rows(&drives, &expanded);
        assert_eq!(rows.len(), 6);
        assert_eq!(
            rows[0].target,
            SidebarTarget::LibraryRoot(PathBuf::from("/lib"))
        );
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[0].parent, None);

        // Directories sorted alphabetically before direct shoots.
        assert_eq!(
            rows[1].target,
            SidebarTarget::Directory {
                root_path: PathBuf::from("/lib"),
                rel_dir: "2020".into(),
            }
        );
        assert_eq!(rows[1].depth, 1);
        assert_eq!(
            rows[1].parent,
            Some(SidebarTarget::LibraryRoot(PathBuf::from("/lib")))
        );
        assert!(matches!(
            rows[1].kind,
            SidebarRowKind::Directory {
                shoot_count: 1,
                expanded: false,
                ..
            }
        ));

        assert_eq!(
            rows[2].target,
            SidebarTarget::Directory {
                root_path: PathBuf::from("/lib"),
                rel_dir: "2026".into(),
            }
        );
        assert!(matches!(
            rows[2].kind,
            SidebarRowKind::Directory {
                shoot_count: 2,
                expanded: false,
                ..
            }
        ));

        // Direct shoots "." and "2026" appear distinctly from Directory("2026").
        assert_eq!(
            rows[3].target,
            SidebarTarget::Shoot(PathBuf::from("/lib/."))
        );
        assert_eq!(
            rows[4].target,
            SidebarTarget::Shoot(PathBuf::from("/lib/2026"))
        );

        // Offline root starts collapsed.
        assert_eq!(
            rows[5].target,
            SidebarTarget::LibraryRoot(PathBuf::from("/archive2019"))
        );
        assert!(matches!(
            rows[5].kind,
            SidebarRowKind::LibraryRoot {
                status: DriveStatus::Offline,
                expanded: false,
                shoot_count: 1,
                ..
            }
        ));

        // Expand 2026/ and 2026/jobs/ plus offline root & 2019/.
        expanded.insert(SidebarTarget::Directory {
            root_path: PathBuf::from("/lib"),
            rel_dir: "2026".into(),
        });
        expanded.insert(SidebarTarget::Directory {
            root_path: PathBuf::from("/lib"),
            rel_dir: "2026/jobs".into(),
        });
        expanded.insert(SidebarTarget::LibraryRoot(PathBuf::from("/archive2019")));
        expanded.insert(SidebarTarget::Directory {
            root_path: PathBuf::from("/archive2019"),
            rel_dir: "2019".into(),
        });

        let expanded_rows = build_visible_sidebar_rows(&drives, &expanded);
        assert!(expanded_rows.iter().any(|r| {
            r.depth == 3
                && r.target
                    == SidebarTarget::Shoot(PathBuf::from("/lib/2026/jobs/2026-12-23-portrait"))
                && r.parent
                    == Some(SidebarTarget::Directory {
                        root_path: PathBuf::from("/lib"),
                        rel_dir: "2026/jobs".into(),
                    })
        }));
        assert!(expanded_rows.iter().any(|r| {
            r.depth == 2
                && r.target
                    == SidebarTarget::Shoot(PathBuf::from("/archive2019/2019/2019-08-01-alps"))
                && matches!(r.kind, SidebarRowKind::Shoot { offline: true, .. })
        }));
    }

    #[test]
    fn shoot_ancestor_targets_returns_root_then_directories() {
        let drives = sample_drives();
        let ancestors =
            shoot_ancestor_targets(&drives, Path::new("/lib/2026/jobs/2026-12-23-portrait"));
        assert_eq!(
            ancestors,
            vec![
                SidebarTarget::LibraryRoot(PathBuf::from("/lib")),
                SidebarTarget::Directory {
                    root_path: PathBuf::from("/lib"),
                    rel_dir: "2026".into(),
                },
                SidebarTarget::Directory {
                    root_path: PathBuf::from("/lib"),
                    rel_dir: "2026/jobs".into(),
                },
            ]
        );
        assert!(shoot_ancestor_targets(&drives, Path::new("/missing")).is_empty());
    }

    #[test]
    fn fuzzy_match_shoots_ranks_online_and_offline_shoots() {
        let drives = sample_drives();

        let all = fuzzy_match_shoots(&drives, "");
        assert_eq!(all.len(), 6);

        let lof = fuzzy_match_shoots(&drives, "lof");
        assert_eq!(lof.len(), 1);
        assert_eq!(lof[0].rel_path, "2026/2026-12-22-lofoten");
        assert!(!lof[0].offline);

        // Multi-token across drive name + date + slug on an offline drive.
        let alps = fuzzy_match_shoots(&drives, "arch 2019 alp");
        assert_eq!(alps.len(), 1);
        assert_eq!(alps[0].drive_name, "Archive2019");
        assert!(alps[0].offline);

        // Subsequence match ("lft" -> "lofoten").
        let sub = fuzzy_match_shoots(&drives, "lft");
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].rel_path, "2026/2026-12-22-lofoten");

        assert!(fuzzy_match_shoots(&drives, "nonexistent-xyz").is_empty());
    }
}
