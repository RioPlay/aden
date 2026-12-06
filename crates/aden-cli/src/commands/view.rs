// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//! `aden view` — render a graph slice as a standalone, offline browser page.
//!
//! Reuses `viz`'s JSON slice (so the viewer can never diverge from the text
//! formats), inlines it into a single lightweight HTML page (`const DATA = {…}`
//! — no runtime `fetch` and no bundled third-party graph libraries, so it works
//! from `file://`), writes it out, and optionally opens it in the default
//! browser. Gated behind the opt-in `view` cargo feature so default builds
//! carry zero embedded HTML/JS.

use std::path::{Path, PathBuf};

const SIMPLE_HTML: &str = include_str!("../../assets/view-simple.html");

// A CLI command handler — its parameters mirror the subcommand's flags 1:1, so a
// bundle struct would only add indirection.
#[allow(clippy::too_many_arguments)]
pub fn cmd_view(
    path: &Path,
    anchor: Option<&str>,
    mode: &str,
    depth: usize,
    open: bool,
    out: Option<&Path>,
    editor: &str,
    scope: Option<&str>,
    resolution: f64,
) -> Result<(), Box<dyn std::error::Error>> {
    // A bare `aden view` (no anchor, default mode) opens the whole-graph view.
    let mode = if anchor.is_none() && mode == "blast" {
        "graph"
    } else {
        mode
    };
    let depth = depth.max(3);
    let mut value = super::viz::viz_value_for(path, anchor, mode, depth, scope, resolution, true)?;
    if let Some(object) = value.as_object_mut() {
        for key in [
            "activity",
            "all_anchors",
            "all_anchors_total",
            "communities",
        ] {
            object.remove(key);
        }
    }
    let simple_data = serialize_script_json(&value)?;

    let out_path: PathBuf = match out {
        Some(p) => p.to_path_buf(),
        None => {
            let project = crate::util::find_project_root(path)
                .file_name()
                .and_then(|n| n.to_str())
                .map(slug)
                .unwrap_or_else(|| "project".to_string());
            let anchor_slug = anchor
                .map(|a| format!("-{}", slug(a.rsplit(['#', '/']).next().unwrap_or(a))))
                .unwrap_or_default();
            std::env::temp_dir().join(format!("aden-view-{project}{anchor_slug}.html"))
        }
    };

    let html = SIMPLE_HTML
        .replace(
            "/*SEARCH_HELPERS*/",
            include_str!("../../assets/viewer-search.js"),
        )
        .replace(
            "/*CONTEXT_HELPERS*/",
            include_str!("../../assets/viewer-context.js"),
        )
        // Replace only the quoted assignments. JSON string encoding handles
        // Windows backslashes, quotes, Unicode, and `</script>` safely while
        // leaving the placeholder guard in editorUrl() untouched.
        .replace(
            "\"/*EDITOR*/\"",
            &script_json_string(&editor_template(editor)),
        )
        .replace("\"/*RICH_VIEW*/\"", "\"\"")
        .replace("/*ADEN_DATA*/", &simple_data);

    std::fs::write(&out_path, html)?;
    println!("Wrote {}", out_path.display());

    if open {
        match open_in_browser(&out_path) {
            Ok(()) => println!("Opened in your default browser."),
            Err(e) => println!("Could not auto-open ({e}); open the file above manually."),
        }
    }
    Ok(())
}

/// Hardened JSON serialization for embedding directly inside `<script>` tags:
/// escaping `</` to `<\\/` preserves valid JSON while preventing HTML end-tag injection.
fn serialize_script_json(value: &serde_json::Value) -> Result<String, serde_json::Error> {
    Ok(serde_json::to_string(value)?.replace("</", "<\\/"))
}

/// Encode a JavaScript string literal embedded in an HTML `<script>` element.
fn script_json_string(value: &str) -> String {
    serde_json::to_string(value)
        .expect("serializing a string cannot fail")
        .replace("</", "<\\/")
}

/// Map an editor alias (or a custom `{file}`/`{line}` URI template) to the template
/// the viewer uses for "open in editor" links. Browsers route the registered custom
/// scheme straight to the desktop app, so no server is involved.
fn editor_template(editor: &str) -> String {
    match editor {
        "auto" => return detect_editor_template(),
        "vscode" | "code" => "vscode://file{file}:{line}",
        "vscodium" | "codium" => "vscodium://file{file}:{line}",
        "cursor" => "cursor://file{file}:{line}",
        "zed" => "zed://file{file}:{line}",
        "idea" | "jetbrains" => "idea://open?file={file}&line={line}",
        custom if custom.contains("{file}") => custom,
        _ => "vscode://file{file}:{line}",
    }
    .to_string()
}

/// Pick the URI scheme of an editor that is actually installed, so the default
/// "open in editor" link lands somewhere.
fn detect_editor_template() -> String {
    for (bin, alias) in [
        ("code", "vscode"),
        ("codium", "codium"),
        ("cursor", "cursor"),
        ("zed", "zed"),
        ("idea", "idea"),
    ] {
        if binary_on_path(bin) {
            return editor_template(alias);
        }
    }
    editor_template("vscode")
}

/// Sanitise a raw name into a safe, readable filename segment: lowercase, runs of
/// non-alphanumeric chars collapsed to a single `-`, leading/trailing `-` stripped.
fn slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_dash = true;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    if out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("project");
    }
    out
}

/// True if `bin` resolves to an executable on PATH (the same probe a shell does).
fn binary_on_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        let p = dir.join(bin);
        let exe = if cfg!(windows) {
            dir.join(format!("{bin}.exe")).is_file()
        } else {
            false
        };
        exe || p.is_file()
    })
}

fn uri_path(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut encoded, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    encoded
}

fn file_url_from_native(native: &str, windows_style: bool) -> String {
    let normalized = if windows_style {
        let slashed = native.replace('\\', "/");
        if let Some(rest) = slashed.strip_prefix("//?/UNC/") {
            format!("//{rest}")
        } else {
            slashed.strip_prefix("//?/").unwrap_or(&slashed).to_string()
        }
    } else {
        native.to_string()
    };
    let rooted = if normalized.starts_with('/') {
        normalized
    } else {
        format!("/{normalized}")
    };
    let encoded = uri_path(&rooted);
    if windows_style && encoded.starts_with("//") {
        format!("file:{encoded}")
    } else {
        format!("file://{encoded}")
    }
}

/// Best-effort: open a path in the OS default browser. Never blocks; a missing
/// opener (headless/CI) is reported, not fatal — `--no-open` is the explicit path.
fn open_in_browser(p: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("open");
        command.arg(p);
        command
    } else if cfg!(target_os = "windows") {
        let url = file_url_from_native(&p.to_string_lossy(), true);
        let mut command = std::process::Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler").arg(url);
        command
    } else {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(p);
        command
    };
    cmd.spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{SIMPLE_HTML, file_url_from_native, script_json_string};

    #[test]
    fn simple_viewer_uses_editor_file_and_no_third_party_graph_lib() {
        assert!(SIMPLE_HTML.contains("n.editor_file"));
        assert!(!SIMPLE_HTML.contains("ForceGraph"));
    }

    #[test]
    fn embedded_links_are_uri_and_script_safe() {
        assert_eq!(
            file_url_from_native("/tmp/viewer path/graph #1 Š.html", false),
            "file:///tmp/viewer%20path/graph%20%231%20%C5%A0.html"
        );
        assert_eq!(
            file_url_from_native(r"/tmp/literal\backslash.html", false),
            "file:///tmp/literal%5Cbackslash.html"
        );
        assert_eq!(
            file_url_from_native(r"C:\viewer path\graph #1.html", true),
            "file:///C:/viewer%20path/graph%20%231.html"
        );
        assert_eq!(
            file_url_from_native(r"\\server\share\graph #1.html", true),
            "file://server/share/graph%20%231.html"
        );
        assert_eq!(
            file_url_from_native(r"\\?\C:\viewer\graph.html", true),
            "file:///C:/viewer/graph.html"
        );
        let encoded = script_json_string("C:\\repo\\\"x\"</script>.rs");
        assert!(encoded.starts_with('"') && encoded.ends_with('"'));
        assert!(encoded.contains("C:\\\\repo"));
        assert!(encoded.contains("<\\/script>"));
        assert!(!encoded.contains("</script>"));
    }
}
