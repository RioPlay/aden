// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_REEXPORT_HOPS: usize = 16;

/// Keep one configuration snapshot per Python project for fingerprinting and linking.
#[derive(Default)]
pub(super) struct PythonImportConfigs {
    projects: HashMap<PathBuf, PythonImportConfig>,
    directories: HashMap<PathBuf, PathBuf>,
    initializers: HashSet<PathBuf>,
}

impl PythonImportConfigs {
    pub(super) fn prepare<'a>(&mut self, sources: impl IntoIterator<Item = &'a Path>) {
        let mut changed_projects = HashSet::new();
        let mut root_cache = aden_parse::ProjectRootCache::default();
        for source in sources {
            let Some(directory) = python_directory(source) else {
                continue;
            };
            let project = self
                .directories
                .entry(directory.to_path_buf())
                .or_insert_with(|| root_cache.infer_project_root_for_file(source));
            let config = self.projects.entry(project.clone()).or_insert_with(|| {
                PythonImportConfig::load(project).unwrap_or_else(|error| PythonImportConfig {
                    unreadable_manifest: Some(error.to_string()),
                    unsupported_layout: true,
                    ..PythonImportConfig::default()
                })
            });
            let initializer = source.file_name().is_some_and(|name| name == "__init__.py")
                && self.initializers.insert(source.to_path_buf());
            let relative = lexical_project_relative(project, source)
                .unwrap_or_else(|| crate::util::project_relative(project, source));
            if relative.is_relative() {
                let relative = crate::util::normalize_sep(&relative);
                if config.python_files.insert(relative.clone()) {
                    changed_projects.insert(project.clone());
                }
                if initializer && let Some(exports) = read_package_reexports(source) {
                    let package = relative.strip_suffix("/__init__.py").unwrap_or("");
                    config.reexports.insert(package.to_owned(), exports);
                    changed_projects.insert(project.clone());
                }
            }
            if config.fingerprint.is_empty() {
                changed_projects.insert(project.clone());
            }
        }
        for project in changed_projects {
            let config = self
                .projects
                .get_mut(&project)
                .expect("prepared Python project");
            config.fingerprint = aden_core::hash_source(&format!(
                "{}:{}:{}:{:?}:{:?}",
                project.display(),
                config.manifest_digest,
                config.default_root,
                config.reexports,
                config.python_files,
            ));
        }
    }

    pub(super) fn unreadable_manifest(&self) -> Option<&str> {
        self.projects
            .values()
            .find_map(|project| project.unreadable_manifest.as_deref())
    }

    pub(super) fn for_source(&self, source: &Path) -> Option<(&Path, &PythonImportConfig)> {
        let project = self.directories.get(python_directory(source)?)?;
        Some((project.as_path(), self.projects.get(project)?))
    }
}

fn python_directory(source: &Path) -> Option<&Path> {
    (source.extension()?.to_str()? == "py").then_some(source.parent()?)
}

/// Project roots are canonicalized, but discovery can supply ordinary drive
/// paths. Compare both spellings before falling back to filesystem resolution.
fn lexical_project_relative(project: &Path, source: &Path) -> Option<PathBuf> {
    if let Ok(relative) = source.strip_prefix(project) {
        return Some(relative.to_path_buf());
    }
    #[cfg(windows)]
    {
        let project = aden_paths::strip_verbatim(project);
        let source = aden_paths::strip_verbatim(source);
        source.strip_prefix(project).ok().map(Path::to_path_buf)
    }
    #[cfg(not(windows))]
    None
}

#[cfg(all(test, windows))]
#[test]
fn python_paths_accept_mixed_windows_prefixes_without_broadening_scope() {
    let project = Path::new(r"\\?\C:\workspace\project");
    let source = Path::new(r"C:\workspace\project\pkg\task.py");
    assert!(source.strip_prefix(project).is_err());
    assert_eq!(
        lexical_project_relative(project, source).as_deref(),
        Some(Path::new(r"pkg\task.py"))
    );
    assert_eq!(
        lexical_project_relative(project, Path::new(r"C:\workspace\project-other\task.py")),
        None
    );
}

#[derive(Default)]
pub(super) struct PythonImportConfig {
    pub(super) fingerprint: String,
    default_root: String,
    package_dirs: HashMap<String, String>,
    unsupported_layout: bool,
    detect_src: bool,
    manifest_digest: String,
    unreadable_manifest: Option<String>,
    reexports: BTreeMap<String, BTreeMap<String, String>>,
    // Changes to available module paths can change an otherwise untouched caller's target.
    // Invalidate the project's Python records on any Python path addition or removal.
    python_files: BTreeSet<String>,
}

impl PythonImportConfig {
    fn load(project: &Path) -> io::Result<Self> {
        let path = project.join("pyproject.toml");
        let mut config = Self::default();
        let Some(bytes) = read_layout_file(&path)
            .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))?
        else {
            let path = project.join("setup.py");
            if let Some(bytes) = read_layout_file(&path)
                .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))?
            {
                config.manifest_digest = aden_core::stable_hash(&bytes);
                if let Some(text) = safe_layout_source(&bytes)
                    && let Ok(Some(root)) =
                        aden_parse::python_resolver::static_setup_package_root(text)
                    && let Some(dir) = relative_directory(&root)
                {
                    config.default_root = dir;
                }
            }
            return Ok(config);
        };
        if let Some(text) = safe_layout_source(&bytes)
            && let Ok(manifest) = toml::from_str::<toml::Table>(text)
        {
            config.read_layout(&manifest);
        } else {
            config.unsupported_layout = true;
        }
        config.manifest_digest = aden_core::stable_hash(&bytes);
        Ok(config)
    }

    fn read_layout(&mut self, manifest: &toml::Table) {
        let tool = manifest.get("tool");
        let backend = manifest
            .get("build-system")
            .and_then(|build| build.get("build-backend"))
            .and_then(toml::Value::as_str);
        if backend == Some("uv_build")
            && let Some(root) = tool
                .and_then(|tool| tool.get("uv"))
                .and_then(|uv| uv.get("build-backend"))
                .and_then(|settings| settings.get("module-root"))
        {
            if let Some(dir) = root.as_str().and_then(relative_directory) {
                self.default_root = dir;
            } else {
                self.unsupported_layout = true;
            }
            return;
        }
        if backend == Some("hatchling.build")
            && let Some(build) = tool
                .and_then(|tool| tool.get("hatch"))
                .and_then(|hatch| hatch.get("build"))
        {
            let wheel = build
                .get("targets")
                .and_then(|targets| targets.get("wheel"));
            let option = |name| {
                wheel
                    .and_then(|wheel| wheel.get(name))
                    .or_else(|| build.get(name))
            };
            if let Some(packages) = option("packages") {
                self.read_hatch_packages(packages, None);
                return;
            }
            if let Some(included) = option("only-include") {
                let prefix =
                    match option("sources") {
                        None => Some(String::new()),
                        Some(sources) => sources.as_array().map(Vec::as_slice).and_then(
                            |sources| match sources {
                                [root] => root.as_str().and_then(relative_directory),
                                _ => None,
                            },
                        ),
                    };
                if let Some(prefix) = prefix {
                    self.read_hatch_packages(included, Some(&prefix));
                } else {
                    self.unsupported_layout = true;
                }
                return;
            }
        }
        let setuptools = tool.and_then(|tool| tool.get("setuptools"));
        if let Some(dirs) = setuptools.and_then(|settings| settings.get("package-dir")) {
            let Some(dirs) = dirs.as_table() else {
                self.unsupported_layout = true;
                return;
            };
            for (package, value) in dirs {
                if let Some(dir) = value.as_str().and_then(relative_directory) {
                    self.package_dirs.insert(package.clone(), dir);
                } else {
                    self.unsupported_layout = true;
                }
            }
            if let Some(default) = self.package_dirs.remove("") {
                self.default_root = default;
            }
        } else if let Some(where_) = setuptools
            .and_then(|settings| settings.get("packages"))
            .and_then(|packages| packages.get("find"))
            .and_then(|find| find.get("where"))
        {
            if let Some([root]) = where_.as_array().map(Vec::as_slice)
                && let Some(dir) = root.as_str().and_then(relative_directory)
            {
                self.default_root = dir;
            } else {
                self.unsupported_layout = true;
            }
        } else if let Some(packages) = tool
            .and_then(|tool| tool.get("poetry"))
            .and_then(|poetry| poetry.get("packages"))
            .and_then(toml::Value::as_array)
        {
            for package in packages {
                if let Some(name) = package.get("include").and_then(toml::Value::as_str)
                    && !name.is_empty()
                    && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                    && package.get("to").is_none()
                    && let Some(from) = package
                        .get("from")
                        .and_then(toml::Value::as_str)
                        .and_then(relative_directory)
                {
                    self.package_dirs
                        .insert(name.to_owned(), join_module(&from, name));
                }
            }
        } else if setuptools
            .is_none_or(|s| s.get("packages").is_none() && s.get("py-modules").is_none())
            && backend.is_none_or(|backend| {
                backend == "setuptools.build_meta"
                    || backend == "setuptools.build_meta:__legacy__"
                    || backend == "hatchling.build"
                    || backend == "uv_build"
                    || backend == "poetry.core.masonry.api"
                    || backend == "flit_core.buildapi"
            })
        {
            self.detect_src = true;
        }
    }

    /// Map literal package directories to their installed top-level names.
    fn read_hatch_packages(&mut self, packages: &toml::Value, source_prefix: Option<&str>) {
        let Some(packages) = packages.as_array() else {
            self.unsupported_layout = true;
            return;
        };
        for package in packages {
            let Some(path) = package.as_str().and_then(relative_directory) else {
                self.unsupported_layout = true;
                return;
            };
            let name = match source_prefix {
                None => path.rsplit('/').next().unwrap_or(&path),
                Some("") => &path,
                Some(prefix) => path
                    .strip_prefix(prefix)
                    .and_then(|suffix| suffix.strip_prefix('/'))
                    .unwrap_or(""),
            };
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || self.package_dirs.contains_key(name)
            {
                self.unsupported_layout = true;
                return;
            }
            self.package_dirs.insert(name.to_owned(), path);
        }
    }

    /// Translate absolute from-imports to a project-relative file or package lookup.
    pub(super) fn qualify_calls(&self, caller: &str, callees: &mut Vec<String>) {
        let caller_package = caller.rsplit_once('/').map_or("", |(dir, _)| dir);
        callees.retain_mut(|callee| {
            let Some(mut import) = callee.strip_prefix("py-import:") else {
                return true;
            };
            let mut package = caller_package.to_owned();
            for _ in 0..MAX_REEXPORT_HOPS {
                let Some((path, package_only, symbol)) = self.import_location(import, &package)
                else {
                    return false;
                };
                if let Some(target) = self
                    .reexports
                    .get(&path)
                    .and_then(|exports| exports.get(symbol))
                {
                    import = target;
                    package = path;
                    continue;
                }
                let marker = if package_only { "/" } else { "" };
                *callee = format!("py-import:{path}{marker}#{symbol}");
                return true;
            }
            false
        });
    }

    fn import_location<'a>(
        &self,
        import: &'a str,
        caller_package: &str,
    ) -> Option<(String, bool, &'a str)> {
        let qualified = import.trim_start_matches('.');
        let relative_levels = import.len() - qualified.len();
        if relative_levels == 0 {
            if self.unsupported_layout {
                return None;
            }
            let (module, symbol) = qualified.rsplit_once('.')?;
            let sibling = join_module(caller_package, module);
            let script_sibling = !caller_package.is_empty()
                && !self
                    .python_files
                    .contains(&format!("{caller_package}/__init__.py"))
                && self.has_module(&sibling);
            if caller_package == "scripts" && script_sibling {
                return Some((sibling, false, symbol));
            }
            let (path, package_only) = self.module_path(module)?;
            if script_sibling && path != sibling {
                // With two targets, execution mode decides which module wins.
                return (!self.has_module(&path)).then_some((sibling, false, symbol));
            }
            return Some((path, package_only, symbol));
        }
        let (module, symbol) = qualified.rsplit_once('.').unwrap_or(("", qualified));
        let mut package = caller_package;
        for _ in 1..relative_levels {
            package = package.rsplit_once('/')?.0;
        }
        if module.is_empty() {
            Some((package.to_owned(), true, symbol))
        } else {
            Some((join_module(package, module), false, symbol))
        }
    }

    fn has_module(&self, path: &str) -> bool {
        self.python_files.contains(&format!("{path}.py"))
            || self.python_files.contains(&format!("{path}/__init__.py"))
    }

    fn module_path(&self, module: &str) -> Option<(String, bool)> {
        let mut prefix = module;
        loop {
            if let Some(dir) = self.package_dirs.get(prefix) {
                let suffix = &module[prefix.len()..];
                return Some(match suffix.strip_prefix('.') {
                    Some(suffix) => (join_module(dir, suffix), false),
                    None => (dir.clone(), true),
                });
            }
            let Some((parent, _)) = prefix.rsplit_once('.') else {
                let path = join_module(&self.default_root, module);
                if self.detect_src {
                    let src = join_module("src", module);
                    if self.has_module(&src) {
                        return (!self.has_module(&path)).then_some((src, false));
                    }
                }
                return Some((path, false));
            };
            prefix = parent;
        }
    }
}

/// Only indexed, readable initializer source can declare re-exports.
fn read_package_reexports(source: &Path) -> Option<BTreeMap<String, String>> {
    let bytes = read_layout_file(source).ok()??;
    let text = safe_layout_source(&bytes)?;
    let exports = aden_parse::python_resolver::static_package_reexports(text).ok()?;
    (!exports.is_empty()).then(|| exports.into_iter().collect())
}

fn read_layout_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn safe_layout_source(bytes: &[u8]) -> Option<&str> {
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    if aden_core::filter::detect_high_confidence_secret(text).is_some() {
        return None;
    }
    Some(text)
}

fn join_module(dir: &str, module: &str) -> String {
    let suffix = module.replace('.', "/");
    if dir.is_empty() {
        suffix
    } else {
        format!("{dir}/{suffix}")
    }
}

fn relative_directory(dir: &str) -> Option<String> {
    let mut parts = Vec::new();
    for component in Path::new(dir).components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_str()?;
                if part.contains(['#', ':', '\\']) || part.chars().any(char::is_control) {
                    return None;
                }
                parts.push(part);
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}
