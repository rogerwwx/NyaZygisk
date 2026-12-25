#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

//! Shared `zn_modules.txt` parser and target matcher used by both `zygiskd` and `monitor`.

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(not(test))]
macro_rules! zn_warn {
    ($($arg:tt)*) => {
        log::warn!($($arg)*)
    };
}

#[cfg(test)]
macro_rules! zn_warn {
    ($($arg:tt)*) => {{
        let _ = format_args!($($arg)*);
    }};
}

/// One `name=`/`path=` scope filter of a `zn_modules.txt` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZnFilter {
    pub is_path: bool,
    pub raw: String,
}

impl ZnFilter {
    /// Renders the filter back to its `name=`/`path=` token form.
    pub fn token(&self) -> String {
        if self.is_path {
            format!("path={}", self.raw)
        } else {
            format!("name={}", self.raw)
        }
    }
}

/// A parsed non-empty `zn_modules.txt` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZnLine {
    pub filters: Vec<ZnFilter>,
    /// Library subpath with `$moduleId`/`${moduleId}` already expanded.
    pub lib_subpath: String,
    pub companion: bool,
}

/// Parsed target rule for non-Zygote/non-`init` native service interception.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZnTargetRule {
    pub is_path: bool,
    pub raw: String,
    pub canonical: Option<PathBuf>,
}

/// Resolved ZN module library matching a specific runtime process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedZnModuleSpec {
    pub canonical_lib: PathBuf,
    pub companion: bool,
}

fn strip_comment_and_cr(line: &str) -> &str {
    let trimmed_cr = line.strip_suffix('\r').unwrap_or(line);
    trimmed_cr.split('#').next().unwrap_or("")
}

fn is_skipped_init_target(val: &str) -> bool {
    matches!(
        val,
        "zygote"
            | "zygote64"
            | "zygote32"
            | "zygote_secondary"
            | "init"
            | "/system/bin/init"
            | "/init"
            | "/system/bin/app_process"
            | "/system/bin/app_process32"
            | "/system/bin/app_process64"
    )
}

/// Expands the `$moduleId`/`${moduleId}` placeholders with the module directory name.
fn expand_module_id(value: &str, module_id: &str) -> String {
    if !value.contains('$') {
        return value.to_string();
    }
    value
        .replace("${moduleId}", module_id)
        .replace("$moduleId", module_id)
}

/// Parses a single `zn_modules.txt` line.
///
/// Accepted grammar (superset of the official template and the YukiSU documentation):
/// `<filter>... [companion] <library> [companion]`, where every filter is
/// `name=<process name>` or `path=<executable path>`, the library is the last token and
/// `companion` may appear on either side of it. `#` starts a comment.
pub fn parse_zn_line(line: &str, module_id: &str) -> Result<ZnLine, &'static str> {
    let mut tokens: Vec<&str> = line.split_whitespace().collect();
    let mut companion = false;
    if tokens.last().copied() == Some("companion") {
        companion = true;
        tokens.pop();
    }
    let Some(lib_token) = tokens.pop() else {
        return Err("missing library path");
    };
    if lib_token == "companion"
        || lib_token.starts_with("name=")
        || lib_token.starts_with("path=")
    {
        return Err("missing library path");
    }
    let lib_subpath = expand_module_id(lib_token, module_id);

    let mut filters = Vec::new();
    for token in tokens {
        if token == "companion" {
            companion = true;
            continue;
        }
        let (is_path, value) = if let Some(v) = token.strip_prefix("name=") {
            (false, v)
        } else if let Some(v) = token.strip_prefix("path=") {
            (true, v)
        } else {
            return Err("invalid filter type, should be path either name");
        };
        if value.is_empty() {
            return Err("empty filter");
        }
        filters.push(ZnFilter {
            is_path,
            raw: expand_module_id(value, module_id),
        });
    }
    if filters.is_empty() {
        return Err("missing scope filter");
    }
    Ok(ZnLine {
        filters,
        lib_subpath,
        companion,
    })
}

pub(crate) fn iter_active_module_dirs(modules_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(dir) = fs::read_dir(modules_dir) else {
        return Vec::new();
    };
    let mut active = Vec::new();
    for entry in dir.flatten() {
        let os_name = entry.file_name();
        let name = os_name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let mod_dir = entry.path();
        if !mod_dir.is_dir() || mod_dir.join("disable").exists() || mod_dir.join("remove").exists()
        {
            continue;
        }
        active.push((name.into_owned(), mod_dir));
    }
    active.sort_by(|a, b| a.0.cmp(&b.0));
    active
}

/// Parses every non-empty line of `zn_file`, logging and skipping malformed lines.
fn parse_zn_file(zn_file: &Path, module_id: &str) -> Vec<ZnLine> {
    let Ok(content) = fs::read_to_string(zn_file) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for raw_line in content.lines() {
        let line = strip_comment_and_cr(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        match parse_zn_line(line, module_id) {
            Ok(parsed) => lines.push(parsed),
            Err(reason) => zn_warn!(
                "ZN: skipping invalid line in {}: '{}' ({})",
                zn_file.display(),
                line.trim(),
                reason
            ),
        }
    }
    lines
}

/// Resolves a parsed library subpath against the module directory.
fn resolve_lib(lib_subpath: &str, mod_dir: &Path) -> PathBuf {
    if lib_subpath.starts_with('/') {
        PathBuf::from(lib_subpath)
    } else {
        mod_dir.join(lib_subpath)
    }
}

/// Summarizes a module's `zn_modules.txt` (`(filters, has_companion)`) for status reporting.
pub fn summarize_module_zn_config(zn_file: &Path) -> Option<(Vec<String>, bool)> {
    let module_id = zn_file
        .parent()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut filters = Vec::new();
    let mut has_companion = false;
    for line in parse_zn_file(zn_file, &module_id) {
        for filter in &line.filters {
            filters.push(filter.token());
        }
        has_companion |= line.companion;
    }
    Some((filters, has_companion))
}

/// Verifies that `canonical_lib` is an active ZN module declared with `companion` under `modules_dir`.
pub fn is_allowed_zn_companion_in(modules_dir: &Path, canonical_lib: &Path) -> bool {
    for (module_id, mod_dir) in iter_active_module_dirs(modules_dir) {
        let zn_file = mod_dir.join("zn_modules.txt");
        let Ok(canonical_mod) = fs::canonicalize(&mod_dir) else {
            continue;
        };
        if !canonical_lib.starts_with(&canonical_mod) || canonical_lib == canonical_mod {
            continue;
        }
        for line in parse_zn_file(&zn_file, &module_id) {
            if !line.companion {
                continue;
            }
            if let Ok(resolved) = fs::canonicalize(resolve_lib(&line.lib_subpath, &mod_dir))
                && resolved == canonical_lib
            {
                return true;
            }
        }
    }
    false
}

fn filter_matches(
    filter: &ZnFilter,
    process_name: &str,
    process_path: &str,
    canon_proc: Option<&PathBuf>,
) -> bool {
    if !filter.is_path {
        match filter.raw.as_str() {
            "zygote" => process_name.contains("zygote") || process_name.contains("app_process"),
            "zygote64" => {
                process_name.contains("zygote64")
                    || process_name.contains("app_process64")
                    || (matches!(process_name, "zygote" | "app_process")
                        && cfg!(target_pointer_width = "64"))
            }
            "zygote32" | "zygote_secondary" => {
                process_name.contains("zygote32")
                    || process_name == "zygote_secondary"
                    || process_name.contains("app_process32")
                    || (matches!(process_name, "zygote" | "app_process")
                        && cfg!(target_pointer_width = "32"))
            }
            _ => process_name == filter.raw,
        }
    } else {
        process_path == filter.raw
            || fs::canonicalize(&filter.raw)
                .ok()
                .is_some_and(|canon_target| {
                    canon_target.to_string_lossy() == process_path
                        || canon_proc == Some(&canon_target)
                })
    }
}

/// Scans `modules_dir/*/zn_modules.txt` for ZN module libraries matching `(process_name, process_path)`.
pub fn scan_matching_zn_specs_in(
    modules_dir: &Path,
    process_name: &str,
    process_path: &str,
) -> Vec<ResolvedZnModuleSpec> {
    let canon_proc = if process_path.is_empty() {
        None
    } else {
        fs::canonicalize(process_path).ok()
    };
    let mut specs = Vec::new();

    for (module_id, mod_dir) in iter_active_module_dirs(modules_dir) {
        let zn_file = mod_dir.join("zn_modules.txt");
        let Ok(canonical_mod) = fs::canonicalize(&mod_dir) else {
            continue;
        };

        for parsed in parse_zn_file(&zn_file, &module_id) {
            if !parsed
                .filters
                .iter()
                .any(|f| filter_matches(f, process_name, process_path, canon_proc.as_ref()))
            {
                continue;
            }

            let candidate = resolve_lib(&parsed.lib_subpath, &mod_dir);
            let Ok(canonical_lib) = fs::canonicalize(&candidate) else {
                zn_warn!(
                    "ZN: module lib `{}` does not exist (from {})",
                    candidate.display(),
                    zn_file.display()
                );
                continue;
            };
            if !canonical_lib.starts_with(&canonical_mod) || canonical_lib == canonical_mod {
                zn_warn!(
                    "ZN module lib `{}` is outside module dir `{}`",
                    canonical_lib.display(),
                    canonical_mod.display()
                );
                continue;
            }
            specs.push(ResolvedZnModuleSpec {
                canonical_lib,
                companion: parsed.companion,
            });
        }
    }

    // One library may be declared on several lines for the same target; keep a single
    // entry and let the companion flag win if any declaration requested it.
    let mut merged: Vec<ResolvedZnModuleSpec> = Vec::new();
    for spec in specs {
        if let Some(existing) = merged
            .iter_mut()
            .find(|s| s.canonical_lib == spec.canonical_lib)
        {
            existing.companion |= spec.companion;
        } else {
            merged.push(spec);
        }
    }
    merged
}

/// Scans `modules_dir/*/zn_modules.txt` for non-Zygote/non-`init` target rules and formats `init_targets`.
pub fn collect_init_targets_in(modules_dir: &Path) -> (Vec<ZnTargetRule>, String) {
    let mut rules = Vec::new();
    let mut seen_lines: Vec<String> = Vec::new();
    let mut targets_blob = String::new();

    let mut append_line = |line: String| {
        if !seen_lines.contains(&line) {
            targets_blob.push_str(&line);
            targets_blob.push('\n');
            seen_lines.push(line);
        }
    };

    for (module_id, mod_dir) in iter_active_module_dirs(modules_dir) {
        let zn_file = mod_dir.join("zn_modules.txt");
        for parsed in parse_zn_file(&zn_file, &module_id) {
            for filter in &parsed.filters {
                if is_skipped_init_target(&filter.raw) {
                    continue;
                }
                if filter.is_path {
                    append_line(format!("path={}", filter.raw));
                    let canonical = fs::canonicalize(&filter.raw).ok();
                    if let Some(ref cp) = canonical {
                        let cp_str = cp.to_string_lossy();
                        if cp_str != filter.raw {
                            append_line(format!("path={cp_str}"));
                        }
                    }
                    rules.push(ZnTargetRule {
                        is_path: true,
                        raw: filter.raw.clone(),
                        canonical,
                    });
                } else {
                    append_line(format!("name={}", filter.raw));
                    rules.push(ZnTargetRule {
                        is_path: false,
                        raw: filter.raw.clone(),
                        canonical: None,
                    });
                }
            }
        }
    }

    (rules, targets_blob)
}

/// Checks whether an `exec`ed program path matches any rule in `rules` (including late APEX mounts).
pub fn matches_zn_target(rules: &[ZnTargetRule], clean_prog: &str) -> bool {
    if clean_prog.is_empty() || rules.is_empty() {
        return false;
    }
    let base = clean_prog
        .rsplit('/')
        .next()
        .unwrap_or(clean_prog);
    let mut prog_canonical: Option<Option<PathBuf>> = None;

    for rule in rules {
        if !rule.is_path {
            if base == rule.raw {
                return true;
            }
            continue;
        }
        if clean_prog == rule.raw {
            return true;
        }
        if let Some(ref canon) = rule.canonical
            && canon.to_string_lossy() == clean_prog
        {
            return true;
        }
        let lazy_canon = if rule.canonical.is_none() {
            let resolved = fs::canonicalize(&rule.raw).ok();
            if let Some(ref rc) = resolved
                && rc.to_string_lossy() == clean_prog
            {
                return true;
            }
            resolved
        } else {
            None
        };

        let prog_res = prog_canonical.get_or_insert_with(|| fs::canonicalize(clean_prog).ok());
        if let Some(prog_path) = prog_res {
            let prog_str = prog_path.to_string_lossy();
            if prog_str == rule.raw {
                return true;
            }
            if let Some(ref canon) = rule.canonical
                && prog_path == canon
            {
                return true;
            }
            if let Some(ref lazy) = lazy_canon
                && prog_path == lazy
            {
                return true;
            }
        }
    }
    false
}

/// Matches the 64-bit ART daemon, including versioned ART APEX paths. The fork injects
/// every native ZN module into artd as an auxiliary target, like `hyos_spawner`.
pub fn is_artd_path(path: &str) -> bool {
    let path = path.strip_suffix(" (deleted)").unwrap_or(path);
    path == "/apex/com.android.art/bin/artd"
        || (path.starts_with("/apex/com.android.art@") && path.ends_with("/bin/artd"))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn parses_zn_targets_skips_disabled_and_resolves_symlinks() {
        let root = std::env::temp_dir().join(format!("nya_zn_cfg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mods = root.join("modules");
        let apex_real = root.join("apex_com.android.art@3500/bin");
        let apex_link = root.join("apex_com.android.art");
        fs::create_dir_all(&apex_real).unwrap();
        let artd_bin = apex_real.join("artd");
        fs::write(&artd_bin, b"\x7FELF").unwrap();
        symlink(root.join("apex_com.android.art@3500"), &apex_link).unwrap();

        let m1 = mods.join("mod_active");
        fs::create_dir_all(&m1).unwrap();
        let artd_link_path = apex_link.join("bin/artd");
        fs::write(
            m1.join("zn_modules.txt"),
            format!(
                "# comment line\r\n\
                 name=zygote64 zygisk/z.so\n\
                 name=init zygisk/bad.so\n\
                 name=vendor.foo-service companion lib64/foo.so # inline comment\r\n\
                 path={} companion lib64/artd_hook.so\r\n",
                artd_link_path.display()
            ),
        )
        .unwrap();
        fs::create_dir_all(m1.join("lib64")).unwrap();
        fs::write(m1.join("lib64/foo.so"), b"\x7FELF").unwrap();
        fs::write(m1.join("lib64/artd_hook.so"), b"\x7FELF").unwrap();

        let m2 = mods.join("mod_disabled");
        fs::create_dir_all(&m2).unwrap();
        fs::write(m2.join("disable"), "").unwrap();
        fs::write(m2.join("zn_modules.txt"), "name=should_skip lib.so\n").unwrap();

        let (rules, blob) = collect_init_targets_in(&mods);
        assert_eq!(rules.len(), 2);
        assert!(blob.contains("name=vendor.foo-service\n"));
        assert!(blob.contains(&format!("path={}\n", artd_link_path.display())));
        assert!(blob.contains(&format!(
            "path={}\n",
            fs::canonicalize(&artd_bin).unwrap().display()
        )));
        assert!(!blob.contains("zygote"));
        assert!(!blob.contains("should_skip"));

        assert!(matches_zn_target(&rules, "/vendor/bin/hw/vendor.foo-service"));
        assert!(matches_zn_target(&rules, &artd_link_path.to_string_lossy()));
        assert!(matches_zn_target(&rules, &artd_bin.to_string_lossy()));
        assert!(!matches_zn_target(&rules, "/system/bin/surfaceflinger"));

        let canon_artd_hook = fs::canonicalize(m1.join("lib64/artd_hook.so")).unwrap();
        assert!(is_allowed_zn_companion_in(&mods, &canon_artd_hook));

        let specs = scan_matching_zn_specs_in(&mods, "artd", &artd_bin.to_string_lossy());
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].canonical_lib, canon_artd_hook);
        assert!(specs[0].companion);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_companion_suffix_module_id_and_multi_filter_lines() {
        let root = std::env::temp_dir().join(format!("nya_zn_cfg_test2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mods = root.join("modules");

        // YukiSU documented order: companion after the library path, plus a ${moduleId} placeholder.
        let m1 = mods.join("mod_suffix");
        fs::create_dir_all(m1.join("lib")).unwrap();
        fs::write(m1.join("lib/libmod_suffix.so"), b"\x7FELF").unwrap();
        fs::write(
            m1.join("zn_modules.txt"),
            "name=adbd lib/lib${moduleId}.so companion\n",
        )
        .unwrap();

        // Several scope filters for the same library.
        let m2 = mods.join("mod_multi");
        fs::create_dir_all(m2.join("lib64")).unwrap();
        fs::write(m2.join("lib64/hook.so"), b"\x7FELF").unwrap();
        fs::write(
            m2.join("zn_modules.txt"),
            "name=logd path=/system/bin/logd lib64/hook.so\n",
        )
        .unwrap();

        // Unknown tokens must not be mistaken for a library path.
        let m3 = mods.join("mod_bad");
        fs::create_dir_all(m3.join("lib")).unwrap();
        fs::write(m3.join("lib/x.so"), b"\x7FELF").unwrap();
        fs::write(
            m3.join("zn_modules.txt"),
            "name=adbd bogus lib/x.so\ncompanion\nname= lib/y.so\n",
        )
        .unwrap();

        let suffix_lib = fs::canonicalize(m1.join("lib/libmod_suffix.so")).unwrap();
        let specs = scan_matching_zn_specs_in(&mods, "adbd", "/system/bin/adbd");
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].canonical_lib, suffix_lib);
        assert!(specs[0].companion);
        assert!(is_allowed_zn_companion_in(&mods, &suffix_lib));

        let logd_specs = scan_matching_zn_specs_in(&mods, "logd", "/system/bin/logd");
        assert_eq!(logd_specs.len(), 1);
        assert!(!logd_specs[0].companion);
        let bad_specs = scan_matching_zn_specs_in(&mods, "adbd", "/system/bin/adbd");
        assert_eq!(bad_specs.len(), 1, "invalid lines must not produce specs");

        let (rules, blob) = collect_init_targets_in(&mods);
        assert!(rules.iter().any(|r| !r.is_path && r.raw == "adbd"));
        assert!(rules.iter().any(|r| !r.is_path && r.raw == "logd"));
        assert!(rules.iter().any(|r| r.is_path && r.raw == "/system/bin/logd"));
        assert!(!blob.contains("bogus"));
        assert!(!blob.contains("companion"));

        let (targets, has_companion) =
            summarize_module_zn_config(&m1.join("zn_modules.txt")).unwrap();
        assert_eq!(targets, vec!["name=adbd".to_string()]);
        assert!(has_companion);
        let (targets, has_companion) =
            summarize_module_zn_config(&m2.join("zn_modules.txt")).unwrap();
        assert_eq!(
            targets,
            vec![
                "name=logd".to_string(),
                "path=/system/bin/logd".to_string()
            ]
        );
        assert!(!has_companion);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_line_rejects_malformed_input() {
        assert_eq!(
            parse_zn_line("name=adbd", "m"),
            Err("missing library path")
        );
        assert_eq!(
            parse_zn_line("name=a companion companion", "m"),
            Err("missing library path")
        );
        assert_eq!(
            parse_zn_line("name=a name=b", "m"),
            Err("missing library path")
        );
        assert_eq!(
            parse_zn_line("name=a path=/system/bin/adbd", "m"),
            Err("missing library path")
        );
        assert_eq!(parse_zn_line("lib/x.so", "m"), Err("missing scope filter"));
        assert_eq!(
            parse_zn_line("name= lib/x.so", "m"),
            Err("empty filter")
        );
        assert_eq!(
            parse_zn_line("name=a foo lib/x.so", "m"),
            Err("invalid filter type, should be path either name")
        );
        assert_eq!(
            parse_zn_line("companion", "m"),
            Err("missing library path")
        );
        assert_eq!(
            parse_zn_line("name=a companion lib/$moduleId.so companion", "mod"),
            Ok(ZnLine {
                filters: vec![ZnFilter {
                    is_path: false,
                    raw: "a".to_string()
                }],
                lib_subpath: "lib/mod.so".to_string(),
                companion: true
            })
        );
        assert_eq!(
            parse_zn_line("name=a companion lib/lib${moduleId}.so", "mod"),
            Ok(ZnLine {
                filters: vec![ZnFilter {
                    is_path: false,
                    raw: "a".to_string()
                }],
                lib_subpath: "lib/libmod.so".to_string(),
                companion: true
            })
        );
    }

    #[test]
    fn zygote_filters_respect_abi_variants() {
        let f64 = ZnFilter {
            is_path: false,
            raw: "zygote64".to_string(),
        };
        assert!(filter_matches(&f64, "app_process64", "/system/bin/app_process64", None));
        assert!(filter_matches(&f64, "zygote64", "/system/bin/app_process64", None));
        assert!(!filter_matches(&f64, "app_process32", "/system/bin/app_process32", None));

        for name in ["zygote32", "zygote_secondary"] {
            let f32 = ZnFilter {
                is_path: false,
                raw: name.to_string(),
            };
            assert!(filter_matches(&f32, "app_process32", "/system/bin/app_process32", None));
            assert!(filter_matches(&f32, "zygote_secondary", "/system/bin/app_process32", None));
            assert!(!filter_matches(&f32, "app_process64", "/system/bin/app_process64", None));
        }

        assert!(is_skipped_init_target("zygote_secondary"));
        assert!(is_skipped_init_target("/system/bin/app_process64"));
    }

    #[test]
    fn artd_paths_match_fork_aux_targets() {
        for p in [
            "/apex/com.android.art/bin/artd",
            "/apex/com.android.art@371000000/bin/artd",
            "/apex/com.android.art@371000000/bin/artd (deleted)",
        ] {
            assert!(is_artd_path(p), "rejected artd path {p}");
        }
        for p in [
            "/apex/com.android.art/bin/art_exec",
            "/apex/com.android.art/bin/dex2oat64",
            "/data/local/tmp/artd",
            "/apex/com.android.art/bin/artd_fake",
            "/apex/com.android.art_fake/bin/artd",
        ] {
            assert!(!is_artd_path(p), "accepted non-artd path {p}");
        }
    }
    #[test]
    fn multi_target_lines_and_zygote_bitness_disambiguation() {
        let root = std::env::temp_dir().join(format!(
            "nya_zn_multi_target_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let mods = root.join("modules");
        let m1 = mods.join("mod_multi");
        fs::create_dir_all(m1.join("lib64")).unwrap();
        fs::write(m1.join("lib64/multi.so"), b"\x7FELF").unwrap();
        fs::write(m1.join("lib64/z64.so"), b"\x7FELF").unwrap();
        fs::write(m1.join("lib64/z32.so"), b"\x7FELF").unwrap();
        fs::write(m1.join("lib64/zany.so"), b"\x7FELF").unwrap();

        let zn_file = m1.join("zn_modules.txt");
        fs::write(
            &zn_file,
            "\
name=svc_a name=svc_b path=/custom/svc_c companion lib64/multi.so
name=zygote64 lib64/z64.so
name=zygote32 lib64/z32.so
name=zygote lib64/zany.so
",
        )
        .unwrap();

        let (targets, has_companion) = summarize_module_zn_config(&zn_file).unwrap();
        assert!(has_companion);
        assert!(targets.contains(&"name=svc_a".to_string()));
        assert!(targets.contains(&"name=svc_b".to_string()));
        assert!(targets.contains(&"path=/custom/svc_c".to_string()));

        let canon_multi = fs::canonicalize(m1.join("lib64/multi.so")).unwrap();
        let canon_z64 = fs::canonicalize(m1.join("lib64/z64.so")).unwrap();
        let canon_z32 = fs::canonicalize(m1.join("lib64/z32.so")).unwrap();
        let canon_zany = fs::canonicalize(m1.join("lib64/zany.so")).unwrap();

        assert_eq!(
            scan_matching_zn_specs_in(&mods, "svc_b", "/vendor/bin/svc_b")
                .iter()
                .map(|s| &s.canonical_lib)
                .collect::<Vec<_>>(),
            vec![&canon_multi]
        );
        assert_eq!(
            scan_matching_zn_specs_in(&mods, "other", "/custom/svc_c")
                .iter()
                .map(|s| &s.canonical_lib)
                .collect::<Vec<_>>(),
            vec![&canon_multi]
        );

        let z64_libs: Vec<PathBuf> = scan_matching_zn_specs_in(&mods, "zygote64", "/system/bin/app_process64")
            .into_iter()
            .map(|s| s.canonical_lib)
            .collect();
        assert!(z64_libs.contains(&canon_z64));
        assert!(z64_libs.contains(&canon_zany));
        assert!(!z64_libs.contains(&canon_z32));

        let z32_libs: Vec<PathBuf> = scan_matching_zn_specs_in(&mods, "zygote32", "/system/bin/app_process32")
            .into_iter()
            .map(|s| s.canonical_lib)
            .collect();
        assert!(z32_libs.contains(&canon_z32));
        assert!(z32_libs.contains(&canon_zany));
        assert!(!z32_libs.contains(&canon_z64));

        let _ = fs::remove_dir_all(&root);
    }
}
