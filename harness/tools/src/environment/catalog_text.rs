//! Catalog text rendered once by the publisher.

use crate::environment::projection::{FsRoute, FsRouteAccess, VfsCatalog};

pub(crate) fn vfs_catalog_text(catalog: &VfsCatalog) -> String {
    let mut text = String::new();
    if catalog.routes.is_empty() {
        text.push_str("  No workspaces are attached to this session.\n");
        return text;
    }
    for route in &catalog.routes {
        text.push_str(&format!("  {}\n", route_line(route)));
    }
    text.push_str(
        "\nThe file tools work on these paths. The files are not on a machine, so commands cannot be run on them.",
    );
    text
}

fn route_line(route: &FsRoute) -> String {
    format!(
        "{:<12} {} - workspace",
        route.path,
        route_access(route.access)
    )
}

fn route_access(access: FsRouteAccess) -> &'static str {
    match access {
        FsRouteAccess::ReadOnly => "read-only",
        FsRouteAccess::ReadWrite => "read/write",
    }
}

#[cfg(test)]
mod tests {
    use crate::environment::projection::{FsRoute, FsRouteAccess, FsRouteAvailability, VfsCatalog};

    use super::*;

    #[test]
    fn vfs_catalog_text_says_no_shell() {
        let catalog = VfsCatalog::new(
            0,
            vec![FsRoute {
                path: crate::fs::FsPath::new("/workspace").unwrap(),
                source_path: None,
                access: FsRouteAccess::ReadWrite,
                workspace_id: "workspace_1".to_owned(),
                availability: FsRouteAvailability::Available,
            }],
        );

        let text = vfs_catalog_text(&catalog);

        assert!(text.contains("/workspace"));
        assert!(text.contains("The file tools work on these paths"));
        assert!(text.contains("commands cannot be run"));
        let none = vfs_catalog_text(&VfsCatalog::new(0, Vec::new()));
        assert!(!none.contains("file tools"), "there may be a machine");
        assert!(!text.contains("workspace_1"));
    }
}
