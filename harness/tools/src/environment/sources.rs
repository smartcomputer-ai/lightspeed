//! Where a machine is searched for instructions and skills.
use environment_protocol::{
    data::{
        fs::TreeFilter,
        scan::{ScanLimits, ScanParams, ScanRoot},
    },
    paths::EnvironmentPath,
};

use crate::untrusted::{MAX_NAME_CHARS, quoted};

/// Folders in which every place can have sources.
const PREFIXES: [&str; 2] = [".agents", ".lightspeed"];

/// A scan for `source`, "prompts" or "skills", below each of `folders`. The caller names them
/// absolutely and in order: the session's directory, the home folder on the machine, and the
/// folder of each connected workspace. The roots keep that order.
///
/// A scan can have more roots than the protocol allows in one request, so the caller splits it.
pub fn scan_query(folders: &[EnvironmentPath], source: &str) -> Result<ScanParams, String> {
    let mut roots = Vec::with_capacity(folders.len() * PREFIXES.len());
    for folder in folders {
        for prefix in PREFIXES {
            let root = environment_client::paths::resolve(folder, &format!("{prefix}/{source}"))
                .map_err(|error| error.to_string())?;
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    // Discovery roots are often hidden (`.agents`) or ignored by a project's
    // ignore files, so both defaults are opted out of below each root.
    Ok(ScanParams {
        roots: roots
            .into_iter()
            .map(|path| ScanRoot {
                path,
                if_none_match: None,
                max_depth: None,
            })
            .collect(),
        filter: TreeFilter {
            include: if source == "prompts" {
                vec!["*.md".into(), "*.txt".into()]
            } else {
                vec!["SKILL.md".into()]
            },
            include_hidden: true,
            include_ignored: true,
            max_depth: Some(if source == "prompts" { 1 } else { 8 }),
            ..TreeFilter::default()
        },
        read_content: true,
        include_digests: false,
        follow_symlinks: true,
        limits: ScanLimits {
            max_entries: 4096,
            max_file_bytes: 64 * 1024,
            max_total_bytes: 2 * 1024 * 1024,
            max_duration_ms: 2000,
        },
    })
}

/// What the model is told about a workspace whose folder on the machine has never been
/// complete, so that nobody takes the missing instructions or skills for all there are.
pub fn incomplete_note(folder: &str, what: &str) -> String {
    format!(
        "The folder {} of a workspace is not complete yet. Its {what} are looked for again with the next run.",
        quoted(folder, MAX_NAME_CHARS)
    )
}

/// Add the working-directory probe to a discovery scan: a root examined at
/// depth 0, so the same observation proves `cwd` is an existing directory
/// (`complete` without entries) instead of a separate `fs/getMetadata`.
/// The probe is the last root of the response.
pub fn with_working_directory_probe(params: &mut ScanParams, cwd: &EnvironmentPath) {
    params.roots.push(ScanRoot {
        path: cwd.clone(),
        if_none_match: None,
        max_depth: Some(0),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folders(paths: &[&str]) -> Vec<EnvironmentPath> {
        paths
            .iter()
            .map(|path| EnvironmentPath::new(*path).unwrap())
            .collect()
    }

    fn roots(query: &ScanParams) -> Vec<&str> {
        query.roots.iter().map(|root| root.path.as_str()).collect()
    }

    #[test]
    fn roots_keep_the_order_of_the_folders_and_appear_once() {
        let folders = folders(&["/work/shop", "/home/dev", "/work/shop", "/home/dev/rules"]);
        assert_eq!(
            roots(&scan_query(&folders, "skills").unwrap()),
            [
                "/work/shop/.agents/skills",
                "/work/shop/.lightspeed/skills",
                "/home/dev/.agents/skills",
                "/home/dev/.lightspeed/skills",
                "/home/dev/rules/.agents/skills",
                "/home/dev/rules/.lightspeed/skills",
            ]
        );
    }

    #[test]
    fn windows_folders_are_resolved_independently_of_the_os_of_the_caller() {
        let query = scan_query(&folders(&["C:/work/project", "D:/Users/dev"]), "skills").unwrap();
        assert_eq!(
            roots(&query),
            [
                "C:/work/project/.agents/skills",
                "C:/work/project/.lightspeed/skills",
                "D:/Users/dev/.agents/skills",
                "D:/Users/dev/.lightspeed/skills"
            ]
        );
    }

    #[test]
    fn discovery_scans_select_by_name_and_probe_the_working_directory() {
        let folders = folders(&["/project", "/home/dev"]);
        let mut params = scan_query(&folders, "skills").unwrap();
        assert_eq!(params.filter.include, vec!["SKILL.md"]);
        assert!(params.filter.include_hidden && params.filter.include_ignored);
        with_working_directory_probe(&mut params, &folders[0]);
        let probe = params.roots.last().unwrap();
        assert_eq!(
            (probe.path.as_str(), probe.max_depth),
            ("/project", Some(0))
        );
        let prompts = scan_query(&folders, "prompts").unwrap();
        assert_eq!(prompts.filter.max_depth, Some(1));
    }
}
