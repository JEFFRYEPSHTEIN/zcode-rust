use std::{
    fs,
    io::{self, Read},
    path::{Component, Path},
};

#[derive(Clone, Copy)]
pub struct Project {
    pub id: &'static str,
    pub name: &'static str,
    pub root: &'static str,
    pub kind: &'static str,
    pub files: &'static [&'static str],
}

const ZCODE_FILES: &[&str] = &[
    "README.en.md",
    "DESIGN.md",
    "package.json",
    "NOTICE.md",
    "apps/zcode-cli/packages/core/src/tool/edit-matchers.ts",
    "apps/zcode-cli/packages/core/src/tool/levenshtein.ts",
    "packages/shared/src/workspaceFileSearch.ts",
    "packages/ui/src/v4/ConversationDraftEmptyState.tsx",
    "packages/ui/src/project-sidebar/ProjectSidebarNavigation.tsx",
];

pub const PROJECTS: &[Project] = &[
    Project {
        id: "ui",
        name: "zcode-ui",
        root: "zcode-ui",
        kind: "Rust · Web",
        files: &[
            "README.md",
            "PROGRESS.ru.md",
            "src/main.rs",
            "assets/style.css",
            "Cargo.toml",
            "src/lib.rs",
            "src/api_browser.rs",
            "src/capabilities_rpc.rs",
            "src/app.rs",
            "src/file_rpc.rs",
            "src/files.rs",
            "src/git_rpc.rs",
            "src/mcp_rpc.rs",
            "src/oauth_rpc.rs",
            "src/state.rs",
            "crates/zcode-core/Cargo.toml",
            "crates/zcode-core/src/lib.rs",
            "crates/zcode-core/src/files.rs",
            "crates/zcode-core/src/search.rs",
            "crates/zcode-core/src/state.rs",
            "crates/zcode-core/src/providers.rs",
            "crates/zcode-core/src/devices.rs",
            "crates/zcode-core/src/usage_analytics.rs",
            "crates/zcode-core/src/tests.rs",
            "src/agent_bridge.rs",
            "src/agent_bridge/attachments.rs",
            "src/rpc_stubs.rs",
            "src/settings_sync_rpc.rs",
            "src/task_groups.rs",
            "src/vql.rs",
            "src/web.rs",
            "src/provider_store.rs",
            "src/setting_store.rs",
            "src/project_store.rs",
            "assets/composer.css",
            "assets/composer.js",
            "assets/provider-store.js",
            "assets/providers.js",
            "assets/providers.css",
            "assets/preferences.css",
            "assets/preferences.js",
            "assets/profile-store.js",
            "assets/appearance.css",
            "assets/appearance.js",
            "assets/capabilities.css",
            "assets/capabilities.js",
            "assets/Z.svg",
            "assets/desktop.js",
            "assets/icons.svg",
            "assets/usage.css",
            "assets/Z-light.svg",
            "assets/agents-en.js",
            "assets/badge.svg",
            "assets/devices.css",
            "assets/devices.js",
            "assets/general-en.js",
            "assets/general.css",
            "assets/general.js",
            "assets/landscape.svg",
            "assets/language.js",
            "assets/mark.svg",
            "assets/motion.css",
            "assets/projects-en.js",
            "assets/projects.css",
            "assets/projects.js",
            "tests/web.rs",
            "tests/provider-store.cjs",
            "tests/profile-store.cjs",
        ],
    },
    Project {
        id: "matcher",
        name: "zcode-match",
        root: "rust",
        kind: "Rust · CLI",
        files: &[
            "src/lib.rs",
            "src/main.rs",
            "tests/edit_match.rs",
            "Cargo.toml",
            "NOTICE.md",
            "wasm.rs",
            "matcher.mjs",
            "bench-preview.json",
        ],
    },
    Project {
        id: "preview",
        name: "preview-4.2.0",
        root: "preview-4.2.0",
        kind: "Rust · TypeScript",
        files: ZCODE_FILES,
    },
    Project {
        id: "upstream",
        name: "ZCode",
        root: "upstream",
        kind: "TypeScript · 4.2.0",
        files: ZCODE_FILES,
    },
];

pub fn project(id: &str) -> Option<Project> {
    PROJECTS.iter().copied().find(|p| p.id == id)
}

// The URL selects a catalogue entry, never a path supplied by the browser.
pub fn read(root: &Path, project: Project, key: &str) -> io::Result<String> {
    read_with_limit(root, project, key, 128 * 1024)
}

pub fn read_with_limit(root: &Path, project: Project, key: &str, limit: u64) -> io::Result<String> {
    let file = project
        .files
        .iter()
        .find(|f| **f == key)
        .ok_or(io::ErrorKind::NotFound)?;
    let mut path = root.to_path_buf();
    for part in Path::new(project.root).join(file).components() {
        let Component::Normal(segment) = part else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        path.push(segment);
        if fs::symlink_metadata(&path)?.is_symlink() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    let metadata = path.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = String::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_string(&mut data)?;
    if data.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(data)
}
