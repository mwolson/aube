//! `aube list` / `ls` — print the resolved dependency tree.
//!
//! Reads `package.json` and the lockfile, walks the resolved graph, and
//! prints the root importer's direct deps (and optionally their transitive
//! subtrees) grouped by dependency type. Mirrors `pnpm list` / `npm ls`
//! closely enough that existing tooling regexes keep working.
//!
//! JSON may inspect installed paths. Listing never writes to disk, contacts
//! the network or takes the project lock.

use aube_lockfile::{DepType, DirectDep, LockedPackage, LockfileGraph};
use aube_util::path::normalize_lexical;
use miette::{Context, IntoDiagnostic, miette};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const AFTER_LONG_HELP: &str = "\
Examples:

  $ aube list
  my-app@1.0.0 /home/user/project

  dependencies:
  ├── express 4.19.2
  ├── lodash 4.17.21
  └── zod 3.23.8

  devDependencies:
  ├── typescript 5.4.5
  └── vitest 1.6.0

  # Show the full transitive tree
  $ aube list --depth Infinity
  my-app@1.0.0 /home/user/project

  dependencies:
  ├─┬ express 4.19.2
  │ ├── accepts 1.3.8
  │ ├── body-parser 1.20.2
  │ └── ...

  # Only direct production deps
  $ aube list --prod

  # Machine-readable: one path per line (real store locations)
  $ aube list --parseable
  /home/user/project
  /home/user/project/node_modules/.aube/express@4.19.2/node_modules/express
  /home/user/project/node_modules/.aube/lodash@4.17.21/node_modules/lodash

  # Filter to a single package
  $ aube list express
";

#[derive(Debug, usage_rs::Args)]
pub struct ListArgs {
    /// Optional package name (or glob-like prefix match) to filter the output
    pub pattern: Option<String>,

    /// Show only devDependencies
    #[usage(short = 'D', long, conflicts = "--prod")]
    pub dev: bool,

    /// List globally-installed packages instead of the project's dependency tree
    #[usage(short = 'g', long)]
    pub global: bool,

    /// Show only production dependencies (skip devDependencies)
    #[usage(short = 'P', long, long = "production", conflicts = "--dev")]
    pub prod: bool,

    /// How deep to render the transitive tree.
    ///
    /// `0` (default) shows only the top-level direct deps. Pass
    /// `9999` (or any large number) for the full graph;
    /// `--depth=Infinity` is accepted for pnpm/npm compat.
    /// `--depth=-1` (pnpm spelling) lists project headers only —
    /// no direct or transitive deps.
    #[usage(long, default = "0")]
    pub depth: Depth,

    /// Output format: one of `default`, `json`, or `parseable`
    #[usage(long, value_enum, default_value_t = ListFormat::Default, default = "default")]
    pub format: ListFormat,

    /// Shortcut for `--format json`.
    ///
    /// Emit a JSON array of package entries.
    #[usage(long, conflicts = "--format")]
    pub json: bool,

    /// List packages from the lockfile only, without checking node_modules.
    #[usage(long)]
    pub lockfile_only: bool,

    /// Show version and path for each entry.
    ///
    /// Default output is already name + version; `--long` adds the
    /// store path for debugging.
    #[usage(long)]
    pub long: bool,

    /// Shortcut for `--format parseable`.
    ///
    /// Emit one tab-separated line per package.
    #[usage(long, conflicts("--format", "--json"))]
    pub parseable: bool,
}

#[derive(Debug, usage_rs::Args)]
pub struct LaArgs {
    #[usage(flatten)]
    pub args: ListArgs,
}

#[derive(Debug, usage_rs::Args)]
pub struct LlArgs {
    #[usage(flatten)]
    pub args: ListArgs,
}

/// Parsed `--depth` value. `include_direct=false` is the pnpm
/// `--depth=-1` shape: list project headers only, no deps. The `max`
/// field caps transitive expansion (0 = direct only, `usize::MAX` for
/// `--depth=Infinity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Depth {
    pub include_direct: bool,
    pub max: usize,
}

impl Depth {
    /// Whether to recurse past the direct-deps layer.
    fn includes_transitive(self) -> bool {
        self.include_direct && self.max >= 1
    }
}

/// `--depth=Infinity` is what pnpm/npm accept for "all the way down".
/// Map it to a very large number so we never actually stop walking.
/// `-1` is pnpm's spelling for "no deps at all" and disables even the
/// direct-deps layer (project header only) — distinct from `0`, which
/// shows direct deps and stops there.
fn parse_depth(s: &str) -> Result<Depth, String> {
    if s.eq_ignore_ascii_case("infinity") || s == "inf" {
        return Ok(Depth {
            include_direct: true,
            max: usize::MAX,
        });
    }
    if s == "-1" {
        return Ok(Depth {
            include_direct: false,
            max: 0,
        });
    }
    let max = s
        .parse::<usize>()
        .map_err(|e| format!("invalid depth {s:?}: {e}"))?;
    Ok(Depth {
        include_direct: true,
        max,
    })
}

impl std::str::FromStr for Depth {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        parse_depth(value)
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, usage_rs::ValueEnum, strum::Display, strum::EnumString,
)]
#[strum(serialize_all = "kebab-case")]
pub enum ListFormat {
    Default,
    Json,
    Parseable,
}

pub async fn run(
    args: ListArgs,
    filter: aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    if args.global {
        return run_global(&args);
    }

    // Workspace root wins over the nearest project root so `aube list`
    // run from inside `packages/foo/` reads the lockfile + manifest at
    // the workspace root instead of the subpackage (which has no
    // lockfile of its own). Plain single-project trees fall back to
    // the project root for free.
    let cwd = crate::dirs::workspace_or_project_root()?;

    // When a workspace filter is set, resolve workspace + selectors
    // first so a no-match case takes the warn-and-exit-0 path before
    // we try to read the lockfile. pnpm prints "No projects matched
    // the filters in <root>" on stdout and exits 0 by default;
    // `--fail-if-no-match` promotes it to an error. In `--parseable`
    // mode no message is printed — machine consumers expect empty
    // stdout when nothing matches. The result is threaded into
    // `run_filtered` so we don't re-walk the workspace on the match
    // path.
    // Resolve the effective output format up front so the no-match
    // suppression below honors `--format parseable` / `--format json`
    // as well as the `--parseable` / `--json` shortcut flags. Without
    // this, `--format parseable --filter=nonexistent` would print the
    // human "No projects matched…" message and corrupt machine-parseable
    // stdout.
    let format = if args.json {
        ListFormat::Json
    } else if args.parseable {
        ListFormat::Parseable
    } else {
        args.format
    };

    let selected = if !filter.is_empty() {
        let workspace_pkgs = aube_workspace::find_workspace_packages(&cwd)
            .map_err(|e| miette!("failed to discover workspace packages: {e}"))?;
        let selected =
            aube_workspace::selector::select_workspace_packages(&cwd, &workspace_pkgs, &filter)
                .map_err(|e| miette!("invalid --filter selector: {e}"))?;
        if selected.is_empty() {
            if filter.fail_if_no_match {
                let shown: Vec<&str> = filter
                    .filters
                    .iter()
                    .chain(filter.filter_prods.iter())
                    .map(String::as_str)
                    .collect();
                return Err(miette!(
                    "{}: filter {shown:?} did not match any workspace package",
                    aube_util::cmd("list")
                ));
            }
            if format == ListFormat::Default {
                println!("No projects matched the filters in {}", cwd.display());
            }
            return Ok(());
        }
        Some(selected)
    } else {
        None
    };

    // Read manifest (needed even for `list` — we print the project name/version
    // at the top, and the lockfile parser needs it for non-pnpm formats).
    // Pure-coordinator workspaces (pnpm-workspace.yaml at the root, no root
    // package.json) read as a default manifest so the lockfile parser still
    // gets the same shape it expects.
    let manifest = super::load_manifest_or_default(&cwd)?;

    // Lockfile may be absent in a brand-new project — treat that as "nothing
    // installed yet" rather than a hard error, and print an empty tree.
    let graph = match crate::commands::parse_lockfile(&cwd, &manifest) {
        Ok(g) => g,
        Err(aube_lockfile::Error::NotFound(_)) => {
            eprintln!(
                "No lockfile found. Run `{}` to populate node_modules.",
                aube_util::cmd("install")
            );
            return Ok(());
        }
        Err(e) => {
            return Err(miette::Report::new(e)).wrap_err("failed to parse lockfile");
        }
    };

    let dep_filter = DepFilter::from_flags(args.prod, args.dev);

    // Resolve `virtualStoreDirMaxLength` once so `--long` mode prints
    // the same `.aube/<name>` filename the linker actually wrote.
    // Passing the default would mis-report long dep_paths on projects
    // that customize the cap via `.npmrc`. `cwd` is the workspace root
    // when one exists, so subpackages inherit the root's settings
    // instead of falling back to defaults.
    let vstore_max_len = super::resolve_virtual_store_dir_max_length_for_cwd(&cwd);
    // Resolve `virtualStoreDir` too — without this, `--long` would
    // always print `./node_modules/.aube/...` even when the user has
    // relocated the virtual store (e.g. `virtualStoreDir=node_modules/vstore`
    // or an out-of-tree absolute path), pointing at a path that
    // doesn't exist.
    let vstore_prefix = super::format_virtual_store_display_prefix(
        &super::resolve_virtual_store_dir_for_cwd(&cwd),
        &cwd,
    );
    let local_dirs = if args.long && format == ListFormat::Default {
        local_dep_dirs(&cwd, &graph)
    } else {
        BTreeMap::new()
    };

    if let Some(selected) = selected {
        return run_filtered(
            &cwd,
            &manifest,
            &graph,
            &args,
            dep_filter,
            &selected,
            vstore_max_len,
            &vstore_prefix,
            &local_dirs,
        );
    }

    match format {
        ListFormat::Default => render_default(
            &cwd,
            &manifest,
            &graph,
            &args,
            dep_filter,
            vstore_max_len,
            &vstore_prefix,
            &local_dirs,
        )?,
        ListFormat::Json => render_json(&cwd, &manifest, &graph, &args, dep_filter)?,
        ListFormat::Parseable => render_parseable(&graph, &args, dep_filter)?,
    }

    Ok(())
}

/// Where `--long` points a direct dep that has no virtual-store entry,
/// keyed by dep_path: a `link:` dep's target, or the member's own
/// directory for a workspace dep with no package entry.
fn local_dep_dirs(root: &std::path::Path, graph: &LockfileGraph) -> BTreeMap<String, String> {
    let display = |dir: &std::path::Path| {
        let dir = aube_util::path::normalize_lexical(&root.join(dir));
        let display = super::format_virtual_store_display_prefix(&dir, root);
        display.trim_end_matches('/').to_string()
    };
    let members = workspace_member_dirs(root, graph);
    let mut dirs = BTreeMap::new();
    for dep in graph.importers.values().flatten() {
        let dir = match graph.get_package(&dep.dep_path) {
            Some(pkg) => match &pkg.local_source {
                Some(aube_lockfile::LocalSource::Link(target)) => Some(display(target)),
                _ => None,
            },
            None => members.get(&dep.name).map(|dir| display(dir)),
        };
        if let Some(dir) = dir {
            dirs.insert(dep.dep_path.clone(), dir);
        }
    }
    dirs
}

fn workspace_member_dirs(root: &Path, graph: &LockfileGraph) -> BTreeMap<String, PathBuf> {
    graph
        .importers
        .keys()
        .filter_map(|importer| {
            let dir = root.join(importer);
            let manifest = aube_manifest::PackageJson::from_path(&dir.join("package.json")).ok()?;
            Some((manifest.name?, normalize_lexical(&dir)))
        })
        .collect()
}

use super::DepFilter;

#[allow(clippy::too_many_arguments)]
fn run_filtered(
    root: &std::path::Path,
    root_manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    args: &ListArgs,
    dep_filter: DepFilter,
    selected: &[aube_workspace::selector::SelectedPackage],
    vstore_max_len: usize,
    vstore_prefix: &str,
    local_dirs: &BTreeMap<String, String>,
) -> miette::Result<()> {
    let format = if args.json {
        ListFormat::Json
    } else if args.parseable {
        ListFormat::Parseable
    } else {
        args.format
    };

    match format {
        ListFormat::Json => {
            let tree = JsonTree::new(root, graph, args);
            let mut values = Vec::new();
            for pkg in selected {
                let importer = super::workspace_importer_path(root, &pkg.dir)?;
                values.push(json_importer_value(
                    &pkg.dir,
                    &pkg.manifest,
                    &tree,
                    dep_filter,
                    &importer,
                ));
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::Value::Array(values))
                    .into_diagnostic()
                    .wrap_err("failed to serialize list output")?
            );
        }
        ListFormat::Default => {
            for (idx, pkg) in selected.iter().enumerate() {
                if idx > 0 {
                    println!();
                }
                let importer = super::workspace_importer_path(root, &pkg.dir)?;
                render_default_for_importer(
                    &pkg.dir,
                    &pkg.manifest,
                    graph,
                    args,
                    dep_filter,
                    &importer,
                    vstore_max_len,
                    vstore_prefix,
                    local_dirs,
                )?;
            }
        }
        ListFormat::Parseable => {
            for pkg in selected {
                // Lead with the package's directory so consumers can
                // find each filtered project on its own line — this is
                // the pnpm `list --filter … --parseable` shape, and
                // works correctly with `--depth=-1` when no deps are
                // listed. The unfiltered `render_parseable` path keeps
                // the legacy deps-only format that other tools depend
                // on (test/list.bats asserts 3-field tab-separated
                // lines).
                println!("{}", pkg.dir.display());
                let importer = super::workspace_importer_path(root, &pkg.dir)?;
                render_parseable_for_importer(graph, args, dep_filter, &importer)?;
            }
        }
    }

    // Keep root_manifest intentionally referenced so future refactors do not
    // accidentally move the root lockfile parse below selection.
    let _ = root_manifest;
    Ok(())
}

/// `aube list -g` — enumerate globally-installed packages. Works entirely
/// off the global directory; no project, no lockfile, no network.
fn run_global(args: &ListArgs) -> miette::Result<()> {
    let layout = super::global::GlobalLayout::resolve()?;
    let mut packages = super::global::scan_packages(&layout.pkg_dir);
    packages.sort_by(|a, b| a.aliases.first().cmp(&b.aliases.first()));

    // For each alias, read its installed version from the install dir's
    // node_modules/<alias>/package.json. Honor the positional name filter
    // the same way the local path does — prefix match, via
    // `matches_pattern` — so `aube list -g semver` shows only that entry.
    let pattern = args.pattern.as_deref();
    let mut rows: Vec<(String, String, std::path::PathBuf)> = Vec::new();
    for pkg in &packages {
        for alias in &pkg.aliases {
            if !matches_pattern(pattern, alias) {
                continue;
            }
            // Match what `global::link_bins` wrote: each per-package
            // install dir honors the user's `modulesDir` setting, so
            // reading back from `node_modules/` hardcoded would miss
            // everything `aube add -g` put in a custom outer dir.
            let manifest = super::project_modules_dir(&pkg.install_dir)
                .join(alias)
                .join("package.json");
            let version = std::fs::read_to_string(&manifest)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| {
                    v.get("version")
                        .and_then(|x| x.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "?".to_string());
            rows.push((alias.clone(), version, pkg.install_dir.clone()));
        }
    }

    // Resolve format the same way the local path does so `--format json`
    // / `--format parseable` work in addition to the `--json`/`--parseable`
    // shortcut flags.
    let format = if args.json {
        ListFormat::Json
    } else if args.parseable {
        ListFormat::Parseable
    } else {
        args.format
    };

    match format {
        ListFormat::Json => {
            let entries: Vec<serde_json::Value> = rows
                .iter()
                .map(|(name, version, path)| {
                    serde_json::json!({
                        "name": name,
                        "version": version,
                        "path": path.to_string_lossy(),
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&entries)
                    .into_diagnostic()
                    .wrap_err("failed to serialize JSON output")?
            );
        }
        ListFormat::Parseable => {
            for (name, version, path) in &rows {
                println!("{}\t{name}\t{version}", path.display());
            }
        }
        ListFormat::Default => {
            if rows.is_empty() {
                eprintln!("(no global packages installed)");
                return Ok(());
            }
            println!("{}", layout.pkg_dir.display());
            let last_idx = rows.len().saturating_sub(1);
            for (i, (name, version, path)) in rows.iter().enumerate() {
                let name = aube_util::terminal::sanitize_inline(name);
                let version = aube_util::terminal::sanitize_inline(version);
                let connector = if i == last_idx {
                    "└── "
                } else {
                    "├── "
                };
                if args.long {
                    println!("{connector}{name} {version} ({})", path.display());
                } else {
                    println!("{connector}{name} {version}");
                }
            }
        }
    }
    Ok(())
}

/// Match the user-supplied name filter (prefix match — mirrors pnpm's
/// loose matching without pulling in a glob dependency).
fn matches_pattern(pat: Option<&str>, name: &str) -> bool {
    match pat {
        None => true,
        // starts_with covers the exact-match case; an empty pattern matches
        // everything, which is the same as passing no pattern at all.
        Some(p) => name.starts_with(p),
    }
}

/// Default tree output, pnpm-style.
#[allow(clippy::too_many_arguments)]
fn render_default(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    args: &ListArgs,
    filter: DepFilter,
    vstore_max_len: usize,
    vstore_prefix: &str,
    local_dirs: &BTreeMap<String, String>,
) -> miette::Result<()> {
    render_default_for_importer(
        cwd,
        manifest,
        graph,
        args,
        filter,
        ".",
        vstore_max_len,
        vstore_prefix,
        local_dirs,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_default_for_importer(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    args: &ListArgs,
    filter: DepFilter,
    importer: &str,
    vstore_max_len: usize,
    vstore_prefix: &str,
    local_dirs: &BTreeMap<String, String>,
) -> miette::Result<()> {
    let project_name = manifest.name.as_deref().unwrap_or("(unnamed)");
    let project_version = manifest.version.as_deref().unwrap_or("");
    let project_name = aube_util::terminal::sanitize_inline(project_name);
    let project_version = aube_util::terminal::sanitize_inline(project_version);
    let project_path = cwd.display();
    println!("{project_name}@{project_version} {project_path}");
    println!();

    // `--depth=-1` lists project headers only — skip dep enumeration
    // entirely. Pnpm's spelling for this case is to suppress everything
    // beyond the project line.
    if !args.depth.include_direct {
        return Ok(());
    }

    let grouped = group_roots(graph, importer, filter, args.pattern.as_deref());
    let sanitize_tree = graph_needs_terminal_sanitization(graph);
    if grouped.prod.is_empty() && grouped.dev.is_empty() && grouped.optional.is_empty() {
        println!("(no dependencies)");
        return Ok(());
    }

    if !grouped.prod.is_empty() {
        println!("dependencies:");
        render_section(
            graph,
            &grouped.prod,
            args,
            vstore_max_len,
            vstore_prefix,
            local_dirs,
            sanitize_tree,
        )?;
    }
    if !grouped.optional.is_empty() {
        if !grouped.prod.is_empty() {
            println!();
        }
        println!("optionalDependencies:");
        render_section(
            graph,
            &grouped.optional,
            args,
            vstore_max_len,
            vstore_prefix,
            local_dirs,
            sanitize_tree,
        )?;
    }
    if !grouped.dev.is_empty() {
        if !grouped.prod.is_empty() || !grouped.optional.is_empty() {
            println!();
        }
        println!("devDependencies:");
        render_section(
            graph,
            &grouped.dev,
            args,
            vstore_max_len,
            vstore_prefix,
            local_dirs,
            sanitize_tree,
        )?;
    }

    Ok(())
}

struct GroupedRoots<'g> {
    prod: Vec<&'g DirectDep>,
    dev: Vec<&'g DirectDep>,
    optional: Vec<&'g DirectDep>,
}

fn group_roots<'g>(
    graph: &'g LockfileGraph,
    importer: &str,
    filter: DepFilter,
    pattern: Option<&str>,
) -> GroupedRoots<'g> {
    let mut prod = Vec::new();
    let mut dev = Vec::new();
    let mut optional = Vec::new();
    for dep in graph
        .importers
        .get(importer)
        .map(|v| v.as_slice())
        .unwrap_or(&[])
    {
        if !filter.keeps(dep.dep_type) {
            continue;
        }
        if !matches_pattern(pattern, &dep.name) {
            continue;
        }
        match dep.dep_type {
            DepType::Production => prod.push(dep),
            DepType::Dev => dev.push(dep),
            DepType::Optional => optional.push(dep),
        }
    }
    prod.sort_by(|a, b| a.name.cmp(&b.name));
    dev.sort_by(|a, b| a.name.cmp(&b.name));
    optional.sort_by(|a, b| a.name.cmp(&b.name));
    GroupedRoots {
        prod,
        dev,
        optional,
    }
}

/// Print one section (dependencies / devDependencies / optionalDependencies)
/// as a tree, honoring `--depth` for transitive expansion.
fn render_section(
    graph: &LockfileGraph,
    roots: &[&DirectDep],
    args: &ListArgs,
    vstore_max_len: usize,
    vstore_prefix: &str,
    local_dirs: &BTreeMap<String, String>,
    sanitize_tree: bool,
) -> miette::Result<()> {
    let last_idx = roots.len().saturating_sub(1);
    for (i, dep) in roots.iter().enumerate() {
        let is_last = i == last_idx;
        let connector = if is_last { "└── " } else { "├── " };
        let pkg = graph.get_package(&dep.dep_path);
        let version = pkg.map(|p| p.version.as_str()).unwrap_or("?");
        let name = if sanitize_tree {
            aube_util::terminal::sanitize_inline(&dep.name)
        } else {
            std::borrow::Cow::Borrowed(dep.name.as_str())
        };
        let version = if sanitize_tree {
            aube_util::terminal::sanitize_inline(version)
        } else {
            std::borrow::Cow::Borrowed(version)
        };
        let extra = if !args.long {
            String::new()
        } else if let Some(dir) = local_dirs.get(&dep.dep_path) {
            // A `link:` or workspace dep points at its own directory, not
            // at a virtual-store entry.
            format!("  ({})", aube_util::terminal::sanitize_inline(dir))
        } else {
            let filename = aube_lockfile::dep_path_filename::dep_path_to_filename(
                &dep.dep_path,
                vstore_max_len,
            );
            let filename = if sanitize_tree {
                aube_util::terminal::sanitize_inline(&filename)
            } else {
                std::borrow::Cow::Borrowed(filename.as_str())
            };
            format!("  ({vstore_prefix}{filename})")
        };
        println!("{connector}{name} {version}{extra}");

        if args.depth.includes_transitive()
            && let Some(pkg) = pkg
        {
            let child_prefix = if is_last { "    " } else { "│   " };
            let mut visited: BTreeSet<String> = BTreeSet::new();
            // Pre-seed with the root's own dep_path so a root→root cycle is
            // caught on the first re-encounter, not one level too late.
            visited.insert(dep.dep_path.clone());
            render_subtree(
                graph,
                pkg,
                child_prefix,
                args,
                1,
                &mut visited,
                vstore_max_len,
                vstore_prefix,
                sanitize_tree,
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render_subtree(
    graph: &LockfileGraph,
    pkg: &LockedPackage,
    prefix: &str,
    args: &ListArgs,
    current_depth: usize,
    visited: &mut BTreeSet<String>,
    vstore_max_len: usize,
    vstore_prefix: &str,
    sanitize_tree: bool,
) {
    if current_depth > args.depth.max {
        return;
    }
    let children: Vec<(&String, &String)> = pkg.dependencies.iter().collect();
    let last = children.len().saturating_sub(1);
    for (i, (name, version)) in children.iter().enumerate() {
        let is_last = i == last;
        let connector = if is_last { "└── " } else { "├── " };
        let dep_path = format!("{name}@{version}");
        let (display_name, display_version) = if sanitize_tree {
            (
                aube_util::terminal::sanitize_inline(name),
                aube_util::terminal::sanitize_inline(version),
            )
        } else {
            (
                std::borrow::Cow::Borrowed(name.as_str()),
                std::borrow::Cow::Borrowed(version.as_str()),
            )
        };
        let extra = if args.long {
            let filename =
                aube_lockfile::dep_path_filename::dep_path_to_filename(&dep_path, vstore_max_len);
            let filename = if sanitize_tree {
                aube_util::terminal::sanitize_inline(&filename)
            } else {
                std::borrow::Cow::Borrowed(filename.as_str())
            };
            format!("  ({vstore_prefix}{filename})")
        } else {
            String::new()
        };
        // Cycle guard: if we've already printed this dep_path in the current
        // walk, mark it as deduped instead of recursing forever.
        let cycle_marker = if visited.contains(&dep_path) {
            " (cycle)"
        } else {
            ""
        };
        println!("{prefix}{connector}{display_name} {display_version}{extra}{cycle_marker}");

        if cycle_marker.is_empty() {
            visited.insert(dep_path.clone());
            if let Some(child) = graph.get_package(&dep_path) {
                let nested_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
                render_subtree(
                    graph,
                    child,
                    &nested_prefix,
                    args,
                    current_depth + 1,
                    visited,
                    vstore_max_len,
                    vstore_prefix,
                    sanitize_tree,
                );
            }
            visited.remove(&dep_path);
        }
    }
}

fn graph_needs_terminal_sanitization(graph: &LockfileGraph) -> bool {
    graph.importers.values().flatten().any(|dep| {
        aube_util::terminal::needs_inline_sanitization(&dep.name)
            || aube_util::terminal::needs_inline_sanitization(&dep.dep_path)
    }) || graph.packages.values().any(|pkg| {
        aube_util::terminal::needs_inline_sanitization(&pkg.version)
            || pkg.dependencies.iter().any(|(name, version)| {
                aube_util::terminal::needs_inline_sanitization(name)
                    || aube_util::terminal::needs_inline_sanitization(version)
            })
    })
}

/// JSON output: a single array with one entry per root importer (matching
/// `pnpm list --json`). Each entry contains `name`, `version`, `path`,
/// and nested `dependencies` / `devDependencies` / `optionalDependencies`
/// maps keyed by name.
fn render_json(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    args: &ListArgs,
    filter: DepFilter,
) -> miette::Result<()> {
    let output = serde_json::Value::Array(vec![json_importer_value(
        cwd,
        manifest,
        &JsonTree::new(cwd, graph, args),
        filter,
        ".",
    )]);
    println!(
        "{}",
        serde_json::to_string_pretty(&output)
            .into_diagnostic()
            .wrap_err("failed to serialize list output")?
    );
    Ok(())
}

fn json_importer_value(
    cwd: &std::path::Path,
    manifest: &aube_manifest::PackageJson,
    tree: &JsonTree<'_>,
    filter: DepFilter,
    importer_path: &str,
) -> serde_json::Value {
    let args = tree.args;
    let grouped = group_roots(tree.graph, importer_path, filter, args.pattern.as_deref());

    let mut importer = serde_json::Map::new();
    importer.insert(
        "name".to_string(),
        serde_json::Value::String(
            manifest
                .name
                .clone()
                .unwrap_or_else(|| "(unnamed)".to_string()),
        ),
    );
    if let Some(v) = manifest.version.clone() {
        importer.insert("version".to_string(), serde_json::Value::String(v));
    }
    importer.insert(
        "path".to_string(),
        serde_json::Value::String(cwd.display().to_string()),
    );

    // `--depth=-1` lists project headers only — emit just name/version/path
    // and skip the dep maps. Pnpm's JSON output mirrors this shape.
    if !args.depth.include_direct {
        return serde_json::Value::Object(importer);
    }

    let modules = normalize_lexical(&cwd.join(&tree.modules));
    let mut visited = BTreeSet::new();
    visited.insert(VisitedNode::Importer(importer_path.to_string()));
    for (section, deps) in [
        ("dependencies", grouped.prod),
        ("devDependencies", grouped.dev),
        ("optionalDependencies", grouped.optional),
    ] {
        if deps.is_empty() {
            continue;
        }
        let mut entries = serde_json::Map::new();
        for dep in deps {
            let entry = tree.build_json_subtree(
                &dep.name,
                tree.graph.get_package(&dep.dep_path),
                tree.graph.direct_dep_version(dep).unwrap_or("?"),
                dep.specifier.as_deref(),
                &modules,
                cwd,
                cwd,
                filter,
                0,
                &mut visited,
            );
            entries.insert(dep.name.clone(), entry);
        }
        importer.insert(section.to_string(), serde_json::Value::Object(entries));
    }

    serde_json::Value::Object(importer)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum VisitedNode {
    Package(String),
    Importer(String),
}

#[derive(Clone, Debug)]
struct WorkspaceMemberInfo {
    importer: String,
    name: String,
    version: Option<String>,
    dir: PathBuf,
}

#[derive(Default)]
struct WorkspaceMembersIndex {
    by_name: BTreeMap<String, WorkspaceMemberInfo>,
    by_dir: BTreeMap<PathBuf, WorkspaceMemberInfo>,
}

impl WorkspaceMembersIndex {
    fn build(root: &Path, graph: &LockfileGraph) -> Self {
        let mut index = Self::default();
        for importer in graph.importers.keys() {
            let dir = normalize_lexical(&root.join(importer));
            let Ok(manifest) = aube_manifest::PackageJson::from_path(&dir.join("package.json"))
            else {
                continue;
            };
            let Some(name) = manifest.name else {
                continue;
            };
            let info = WorkspaceMemberInfo {
                importer: importer.clone(),
                name: name.clone(),
                version: manifest.version,
                dir: dir.clone(),
            };
            index.by_name.insert(name, info.clone());
            index.by_dir.insert(dir, info);
        }
        index
    }
}

/// Extract the target package name from an aliased `workspace:` specifier,
/// e.g. `workspace:@scope/lib@*` -> `@scope/lib`, `workspace:lib@^1` -> `lib`.
/// Returns `None` for non-aliased specifiers such as `workspace:*` or `workspace:^`.
fn workspace_spec_target_name(specifier: &str) -> Option<&str> {
    let rest = specifier.strip_prefix("workspace:")?;
    if let Some(after_at) = rest.strip_prefix('@') {
        let slash = after_at.find('/')?;
        let after_slash = &after_at[slash + 1..];
        let at_idx = after_slash.find('@')?;
        let name = &rest[..1 + slash + 1 + at_idx];
        (!name.is_empty()).then_some(name)
    } else {
        let (name, _) = rest.split_once('@')?;
        (!name.is_empty()).then_some(name)
    }
}

fn candidate_matches_version(candidate: &Path, expected_version: &str) -> bool {
    let pkg_json = candidate.join("package.json");
    let Ok(raw) = std::fs::read_to_string(pkg_json) else {
        return true;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return true;
    };
    val.get("version")
        .and_then(|v| v.as_str())
        .is_none_or(|v| v == expected_version)
}

/// Layout settings belong to the workspace root even for a filtered member.
struct JsonTree<'a> {
    root: &'a Path,
    graph: &'a LockfileGraph,
    args: &'a ListArgs,
    store: PathBuf,
    max_len: usize,
    modules: String,
    hoisted: bool,
    placements: Option<aube_linker::HoistedPlacements>,
    members: std::cell::OnceCell<WorkspaceMembersIndex>,
    isolated_cache: std::cell::RefCell<std::collections::HashMap<&'a str, PathBuf>>,
}

impl<'a> JsonTree<'a> {
    fn new(root: &'a Path, graph: &'a LockfileGraph, args: &'a ListArgs) -> Self {
        // A one-off --node-linker=hoisted can differ from the current settings.
        let placements = if args.lockfile_only || !args.depth.include_direct {
            None
        } else {
            crate::state::read_hoisted_placements(root)
        };
        super::with_settings_ctx(root, |ctx| Self {
            root,
            graph,
            args,
            store: normalize_lexical(&super::resolve_virtual_store_dir(ctx, root)),
            max_len: super::resolve_virtual_store_dir_max_length(ctx),
            modules: aube_settings::resolved::modules_dir(ctx),
            hoisted: placements.is_some()
                || matches!(
                    aube_settings::resolved::node_linker(ctx),
                    aube_settings::resolved::NodeLinker::Hoisted
                ),
            placements,
            members: Default::default(),
            isolated_cache: Default::default(),
        })
    }

    fn members_index(&self) -> &WorkspaceMembersIndex {
        self.members
            .get_or_init(|| WorkspaceMembersIndex::build(self.root, self.graph))
    }

    fn package_dir(
        &self,
        pkg: &'a LockedPackage,
        name: &str,
        modules: &Path,
        owner_dir: &Path,
    ) -> PathBuf {
        if self.hoisted {
            // The same dep_path can be placed under several parents. Walk
            // `<ancestor>/node_modules/<name>` from `owner_dir` up to `self.root`
            // (matching Node's module resolution).
            if !self.args.lockfile_only {
                let start = normalize_lexical(owner_dir);
                let norm_root = normalize_lexical(self.root);
                for ancestor in start.ancestors() {
                    let mut dirs = Vec::with_capacity(2);
                    if ancestor == start && modules != ancestor.join("node_modules") {
                        dirs.push(modules.to_path_buf());
                    }
                    if self.modules != "node_modules" && ancestor == norm_root {
                        dirs.push(ancestor.join(&self.modules));
                    }
                    dirs.push(ancestor.join("node_modules"));
                    for mod_dir in dirs {
                        let candidate = normalize_lexical(&mod_dir.join(name));
                        let present = match &self.placements {
                            Some(map) => map.all_package_dirs(&pkg.dep_path).contains(&candidate),
                            None => {
                                candidate.is_dir()
                                    && candidate_matches_version(&candidate, &pkg.version)
                            }
                        };
                        if present {
                            return candidate;
                        }
                    }
                    if ancestor == norm_root || !ancestor.starts_with(&norm_root) {
                        break;
                    }
                }
                if let Some(path) = self
                    .placements
                    .as_ref()
                    .and_then(|p| p.package_dir(&pkg.dep_path))
                {
                    return path.to_path_buf();
                }
            }
            return normalize_lexical(&self.root.join(&self.modules).join(name));
        }

        if !self.args.lockfile_only
            && let Some(cached) = self.isolated_cache.borrow().get(pkg.dep_path.as_str())
        {
            return cached.clone();
        }
        let path = normalize_lexical(&super::install::materialized_pkg_dir(
            &self.store,
            &pkg.dep_path,
            &pkg.name,
            self.max_len,
            None,
        ));
        // Global-store installs symlink local virtual-store entries to
        // graph-specific directories. The importer's or parent's link
        // also works if the store settings changed since installation.
        if !self.args.lockfile_only {
            let resolved = path
                .canonicalize()
                .or_else(|_| modules.join(name).canonicalize())
                .map(|real| aube_util::path::strip_verbatim_prefix(&real))
                .unwrap_or(path);
            self.isolated_cache
                .borrow_mut()
                .insert(pkg.dep_path.as_str(), resolved.clone());
            return resolved;
        }
        path
    }

    #[allow(clippy::too_many_arguments)]
    fn build_json_subtree(
        &self,
        name: &str,
        pkg: Option<&'a LockedPackage>,
        edge: &str,
        specifier: Option<&str>,
        modules: &Path,
        owner_dir: &Path,
        link_base: &Path,
        filter: DepFilter,
        current_depth: usize,
        visited: &mut BTreeSet<VisitedNode>,
    ) -> serde_json::Value {
        let mut workspace_member: Option<WorkspaceMemberInfo> = None;
        let target = match pkg {
            Some(pkg) => match &pkg.local_source {
                Some(aube_lockfile::LocalSource::Link(target)) => {
                    let abs = normalize_lexical(&self.root.join(target));
                    workspace_member = self.members_index().by_dir.get(&abs).cloned();
                    Some(abs)
                }
                _ => None,
            },
            None => {
                if let Some(rel) = edge.strip_prefix("link:") {
                    let from_base = normalize_lexical(&link_base.join(rel));
                    let from_root = normalize_lexical(&self.root.join(rel));
                    if let Some(member) = self.members_index().by_dir.get(&from_base) {
                        workspace_member = Some(member.clone());
                        Some(from_base)
                    } else if let Some(member) = self.members_index().by_dir.get(&from_root) {
                        workspace_member = Some(member.clone());
                        Some(from_root)
                    } else {
                        Some(from_root)
                    }
                } else {
                    let is_workspace_spec = specifier.is_some_and(|s| s.starts_with("workspace:"));
                    let member_name = specifier
                        .and_then(workspace_spec_target_name)
                        .unwrap_or(name);
                    self.members_index()
                        .by_name
                        .get(member_name)
                        .filter(|member| {
                            is_workspace_spec
                                || member.version.as_deref().is_some_and(|v| v == edge)
                        })
                        .map(|member| {
                            workspace_member = Some(member.clone());
                            member.dir.clone()
                        })
                }
            }
        };
        let from = pkg
            .map(LockedPackage::registry_name)
            .or_else(|| workspace_member.as_ref().map(|m| m.name.as_str()))
            .unwrap_or(name);
        let (path, version) = if let Some(target) = target {
            let path = normalize_lexical(&target);
            // pnpm displays links relative to the declaring importer.
            let relative = pathdiff::diff_paths(&path, link_base).unwrap_or_else(|| path.clone());
            let version = format!("link:{}", relative.to_string_lossy().replace('\\', "/"));
            (path, version)
        } else if let Some(pkg) = pkg {
            (
                self.package_dir(pkg, name, modules, owner_dir),
                pkg.version.clone(),
            )
        } else {
            let version = edge.split('(').next().unwrap_or(edge);
            (normalize_lexical(&modules.join(name)), version.to_string())
        };
        let mut entry = serde_json::json!({
            "from": from,
            "version": version,
            "path": path.to_string_lossy(),
        });

        // Recurse into a workspace member's own dependencies (matching pnpm),
        // guarded by importer path to prevent cycles between members.
        if let Some(member) = workspace_member {
            let key = VisitedNode::Importer(member.importer.clone());
            if !visited.insert(key.clone()) {
                entry["cycle"] = serde_json::Value::Bool(true);
                return entry;
            }
            if current_depth < self.args.depth.max
                && let Some(member_deps) = self.graph.importers.get(&member.importer)
            {
                let mut filtered: Vec<&DirectDep> = member_deps
                    .iter()
                    .filter(|d| filter.keeps(d.dep_type))
                    .collect();
                filtered.sort_by(|a, b| a.name.cmp(&b.name));
                if !filtered.is_empty() {
                    let member_modules = normalize_lexical(&member.dir.join(&self.modules));
                    let mut children = serde_json::Map::new();
                    for dep in filtered {
                        children.insert(
                            dep.name.clone(),
                            self.build_json_subtree(
                                &dep.name,
                                self.graph.get_package(&dep.dep_path),
                                self.graph.direct_dep_version(dep).unwrap_or("?"),
                                dep.specifier.as_deref(),
                                &member_modules,
                                &member.dir,
                                &member.dir,
                                filter,
                                current_depth + 1,
                                visited,
                            ),
                        );
                    }
                    entry["dependencies"] = serde_json::Value::Object(children);
                }
            }
            visited.remove(&key);
            return entry;
        }

        let Some(pkg) = pkg else {
            return entry;
        };
        if let Some(url) = &pkg.tarball_url {
            entry["resolved"] = serde_json::json!(url);
        }
        let key = VisitedNode::Package(pkg.dep_path.clone());
        if !visited.insert(key.clone()) {
            entry["cycle"] = serde_json::Value::Bool(true);
            return entry;
        }
        if current_depth < self.args.depth.max && !pkg.dependencies.is_empty() {
            let child_modules = if self.hoisted {
                path.join("node_modules")
            } else {
                super::install::dep_modules_dir_for(&path, &pkg.name)
            };
            let mut children = serde_json::Map::new();
            for (name, edge) in &pkg.dependencies {
                let child = aube_lockfile::resolve_dep_edge(name, edge, |key| {
                    self.graph.packages.contains_key(key)
                })
                .and_then(|key| self.graph.get_package(&key));
                children.insert(
                    name.clone(),
                    self.build_json_subtree(
                        name,
                        child,
                        edge,
                        None,
                        &child_modules,
                        &path,
                        self.root,
                        filter,
                        current_depth + 1,
                        visited,
                    ),
                );
            }
            entry["dependencies"] = serde_json::Value::Object(children);
        }
        visited.remove(&key);
        entry
    }
}

/// Parseable output: one line per package, tab-separated
/// `<dep_path>\t<name>\t<version>`. Matches `pnpm list --parseable` closely
/// enough for shell pipelines; depth-limited walk, no tree characters.
fn render_parseable(
    graph: &LockfileGraph,
    args: &ListArgs,
    filter: DepFilter,
) -> miette::Result<()> {
    render_parseable_for_importer(graph, args, filter, ".")
}

fn render_parseable_for_importer(
    graph: &LockfileGraph,
    args: &ListArgs,
    filter: DepFilter,
    importer: &str,
) -> miette::Result<()> {
    // `--depth=-1` lists project headers only — skip dep enumeration
    // entirely so the only thing on stdout is the importer dir line
    // emitted by the caller. Without this guard, projects with deps
    // would still print dep records that pnpm suppresses.
    if !args.depth.include_direct {
        return Ok(());
    }

    let grouped = group_roots(graph, importer, filter, args.pattern.as_deref());

    // Collect roots + transitives (respecting --depth) into a BTreeMap so
    // output is stable and deduplicated.
    let mut out: BTreeMap<String, (String, String)> = BTreeMap::new();
    for dep in grouped
        .prod
        .iter()
        .chain(grouped.optional.iter())
        .chain(grouped.dev.iter())
    {
        if let Some(pkg) = graph.get_package(&dep.dep_path) {
            out.insert(
                dep.dep_path.clone(),
                (pkg.name.clone(), pkg.version.clone()),
            );
            if args.depth.includes_transitive() {
                collect_transitive(graph, pkg, args.depth.max, 1, &mut out);
            }
        }
    }

    for (dep_path, (name, version)) in &out {
        println!("{dep_path}\t{name}\t{version}");
    }
    Ok(())
}

fn collect_transitive(
    graph: &LockfileGraph,
    pkg: &LockedPackage,
    max_depth: usize,
    current_depth: usize,
    out: &mut BTreeMap<String, (String, String)>,
) {
    if current_depth > max_depth {
        return;
    }
    for (name, version) in &pkg.dependencies {
        let dep_path = format!("{name}@{version}");
        if out.contains_key(&dep_path) {
            continue;
        }
        if let Some(child) = graph.get_package(&dep_path) {
            out.insert(
                dep_path.clone(),
                (child.name.clone(), child.version.clone()),
            );
            collect_transitive(graph, child, max_depth, current_depth + 1, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{LockedPackage, LockfileGraph};

    fn mk_pkg(name: &str, version: &str, deps: &[(&str, &str)]) -> LockedPackage {
        let mut dependencies = BTreeMap::new();
        for (n, v) in deps {
            dependencies.insert((*n).to_string(), (*v).to_string());
        }
        LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            integrity: None,
            dependencies,
            dep_path: format!("{name}@{version}"),
            ..Default::default()
        }
    }

    #[test]
    fn json_subtree_tags_root_cycle_on_first_reencounter() {
        let mut graph = json_graph();
        graph
            .packages
            .get_mut("ms@2.1.3")
            .unwrap()
            .dependencies
            .insert("@scope/app".into(), "1.0.0".into());
        let dir = tempfile::tempdir().unwrap();
        let output = list_json(dir.path(), &graph, &json_args());
        let app = &output["dependencies"]["@scope/app"];
        let child = &app["dependencies"]["ms"];
        assert!(child.get("cycle").is_none());
        let cycle = &child["dependencies"]["@scope/app"];
        assert_eq!(cycle["cycle"], true);
        assert_eq!(cycle["path"], app["path"]);
        assert!(
            cycle.get("dependencies").is_none(),
            "cycled node should not recurse further"
        );
    }

    fn json_args() -> ListArgs {
        ListArgs {
            pattern: None,
            dev: false,
            prod: false,
            global: false,
            depth: Depth {
                include_direct: true,
                max: usize::MAX,
            },
            format: ListFormat::Json,
            json: true,
            long: false,
            lockfile_only: false,
            parseable: false,
        }
    }

    fn direct(name: &str, version: &str, dep_type: DepType) -> DirectDep {
        DirectDep {
            name: name.into(),
            dep_path: format!("{name}@{version}"),
            dep_type,
            specifier: None,
        }
    }

    fn json_graph() -> LockfileGraph {
        let parent = mk_pkg("@scope/app", "1.0.0", &[("ms", "2.1.3")]);
        let child = mk_pkg("ms", "2.1.3", &[]);
        LockfileGraph {
            importers: BTreeMap::from([(
                ".".into(),
                vec![direct("@scope/app", "1.0.0", DepType::Production)],
            )]),
            packages: BTreeMap::from([
                (parent.dep_path.clone(), parent),
                (child.dep_path.clone(), child),
            ]),
            ..Default::default()
        }
    }

    fn joined(base: &Path, rel: &str) -> PathBuf {
        normalize_lexical(&base.join(rel))
    }

    fn list_json(root: &Path, graph: &LockfileGraph, args: &ListArgs) -> serde_json::Value {
        json_importer_value(
            root,
            &Default::default(),
            &JsonTree::new(root, graph, args),
            DepFilter::All,
            ".",
        )
    }

    #[test]
    fn json_resolves_alias_and_peer_edges_with_their_store_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            "virtualStoreDir: data/../store\nenableGlobalVirtualStore: false\n",
        )
        .unwrap();
        let mut graph = json_graph();
        let mut alias = mk_pkg("my-ms", "2.1.3", &[]);
        alias.alias_of = Some("ms".into());
        alias.tarball_url = Some("https://example.org/ms.tgz".into());
        let mut peer = mk_pkg("@scope/dom", "19.3.0", &[]);
        peer.dep_path.push_str("(react@19.3.0)");
        let deps = &mut graph
            .packages
            .get_mut("@scope/app@1.0.0")
            .unwrap()
            .dependencies;
        deps.insert("my-ms".into(), alias.dep_path.clone());
        deps.insert("@scope/dom".into(), "19.3.0(react@19.3.0)".into());
        graph.packages.insert(alias.dep_path.clone(), alias);
        graph.packages.insert(peer.dep_path.clone(), peer);
        graph
            .importers
            .get_mut(".")
            .unwrap()
            .push(direct("my-ms", "2.1.3", DepType::Dev));

        let output = list_json(root, &graph, &json_args());
        let app = &output["dependencies"]["@scope/app"];
        assert_eq!(app["from"], "@scope/app");
        assert_eq!(
            app["path"],
            joined(root, "store/@scope+app@1.0.0/node_modules/@scope/app")
                .to_str()
                .unwrap()
        );
        assert!(app.get("resolved").is_none());
        let alias = &output["devDependencies"]["my-ms"];
        assert_eq!(
            alias,
            &serde_json::json!({
                "from": "ms", "version": "2.1.3", "resolved": "https://example.org/ms.tgz",
                "path": joined(root, "store/my-ms@2.1.3/node_modules/my-ms")
            })
        );
        assert_eq!(&app["dependencies"]["my-ms"], alias);
        let peer = &app["dependencies"]["@scope/dom"];
        assert_eq!(peer["from"], "@scope/dom");
        assert_eq!(peer["version"], "19.3.0");
        assert_eq!(
            peer["path"],
            joined(
                root,
                "store/@scope+dom@19.3.0_react@19.3.0/node_modules/@scope/dom"
            )
            .to_str()
            .unwrap()
        );
        assert!(!root.join("node_modules").exists());
    }

    #[test]
    fn json_links_are_relative_to_the_importer_with_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("packages/lib")).unwrap();
        std::fs::write(
            root.join("packages/lib/package.json"),
            r#"{"name":"lib","version":"1.0.0"}"#,
        )
        .unwrap();
        let mut graph = LockfileGraph::default();
        graph.importers.insert("packages/lib".into(), vec![]);
        graph.importers.insert(
            "packages/app".into(),
            vec![
                direct("lib", "1.0.0", DepType::Production),
                direct("external", "0.0.0", DepType::Optional),
            ],
        );
        let mut link = mk_pkg("external", "0.0.0", &[]);
        link.local_source = Some(aube_lockfile::LocalSource::Link(
            "packages/../external".into(),
        ));
        graph.packages.insert(link.dep_path.clone(), link);
        let args = json_args();
        let tree = JsonTree::new(root, &graph, &args);
        let output = json_importer_value(
            &joined(root, "packages/app"),
            &Default::default(),
            &tree,
            DepFilter::All,
            "packages/app",
        );
        assert_eq!(
            output["dependencies"]["lib"],
            serde_json::json!({
                "from": "lib", "version": "link:../lib", "path": joined(root, "packages/lib")
            })
        );
        assert_eq!(
            output["optionalDependencies"]["external"],
            serde_json::json!({
                "from": "external", "version": "link:../../external", "path": joined(root, "external")
            })
        );
    }

    #[test]
    fn json_recurses_into_workspace_member_dependencies_and_guards_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("packages/lib")).unwrap();
        std::fs::create_dir_all(root.join("packages/app")).unwrap();
        std::fs::write(
            root.join("packages/lib/package.json"),
            r#"{"name":"@ws/lib","version":"1.0.0"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("packages/app/package.json"),
            r#"{"name":"@ws/app","version":"1.0.0"}"#,
        )
        .unwrap();
        let mut graph = LockfileGraph::default();
        let ms = mk_pkg("ms", "2.1.3", &[]);
        let is_num = mk_pkg("is-number", "7.0.0", &[]);
        graph.packages.insert(ms.dep_path.clone(), ms);
        graph.packages.insert(is_num.dep_path.clone(), is_num);
        graph.importers.insert(
            "packages/lib".into(),
            vec![
                direct("ms", "2.1.3", DepType::Production),
                direct("is-number", "7.0.0", DepType::Dev),
                DirectDep {
                    name: "@ws/app".into(),
                    dep_path: "@ws/app@1.0.0".into(),
                    dep_type: DepType::Production,
                    specifier: Some("workspace:*".into()),
                },
            ],
        );
        graph.importers.insert(
            "packages/app".into(),
            vec![DirectDep {
                name: "lib-alias".into(),
                dep_path: "lib-alias@1.0.0".into(),
                dep_type: DepType::Production,
                specifier: Some("workspace:@ws/lib@*".into()),
            }],
        );

        let args = json_args();
        let tree = JsonTree::new(root, &graph, &args);
        let prod = json_importer_value(
            &joined(root, "packages/app"),
            &Default::default(),
            &tree,
            DepFilter::ProdOnly,
            "packages/app",
        );
        let lib = &prod["dependencies"]["lib-alias"];
        assert_eq!(lib["from"], "@ws/lib");
        assert_eq!(lib["version"], "link:../lib");
        assert_eq!(lib["path"], joined(root, "packages/lib").to_str().unwrap());
        assert_eq!(lib["dependencies"]["ms"]["version"], "2.1.3");
        assert!(
            lib["dependencies"].get("is-number").is_none(),
            "--prod should omit workspace member devDependencies"
        );
        assert_eq!(lib["dependencies"]["@ws/app"]["cycle"], true);
        assert!(
            lib["dependencies"]["@ws/app"].get("dependencies").is_none(),
            "cycled workspace importer should not recurse"
        );

        let all = json_importer_value(
            &root.join("packages/app"),
            &Default::default(),
            &tree,
            DepFilter::All,
            "packages/app",
        );
        assert_eq!(
            all["dependencies"]["lib-alias"]["dependencies"]["is-number"]["version"],
            "7.0.0"
        );

        let depth0_args = ListArgs {
            depth: Depth {
                include_direct: true,
                max: 0,
            },
            ..json_args()
        };
        let depth0_tree = JsonTree::new(root, &graph, &depth0_args);
        let depth0 = json_importer_value(
            &root.join("packages/app"),
            &Default::default(),
            &depth0_tree,
            DepFilter::ProdOnly,
            "packages/app",
        );
        assert!(
            depth0["dependencies"]["lib-alias"]
                .get("dependencies")
                .is_none(),
            "--depth=0 should not recurse into workspace member deps"
        );
    }

    #[test]
    fn json_hoisted_member_walks_up_to_root_node_modules_and_checks_version() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("pnpm-workspace.yaml"), "nodeLinker: hoisted\n").unwrap();
        std::fs::create_dir_all(root.join("packages/app/node_modules/ms")).unwrap();
        std::fs::write(
            root.join("packages/app/node_modules/ms/package.json"),
            r#"{"name":"ms","version":"1.0.0"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("node_modules/ms")).unwrap();
        std::fs::write(
            root.join("node_modules/ms/package.json"),
            r#"{"name":"ms","version":"2.1.3"}"#,
        )
        .unwrap();

        let mut graph = LockfileGraph::default();
        let ms = mk_pkg("ms", "2.1.3", &[]);
        graph.packages.insert(ms.dep_path.clone(), ms);
        graph.importers.insert(
            "packages/app".into(),
            vec![direct("ms", "2.1.3", DepType::Production)],
        );

        let args = json_args();
        let tree = JsonTree::new(root, &graph, &args);
        let output = json_importer_value(
            &joined(root, "packages/app"),
            &Default::default(),
            &tree,
            DepFilter::All,
            "packages/app",
        );
        assert_eq!(
            output["dependencies"]["ms"]["path"],
            joined(root, "node_modules/ms").to_str().unwrap()
        );
    }

    #[test]
    fn json_hoisted_prefers_nested_dependencies_before_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("pnpm-workspace.yaml"), "nodeLinker: hoisted\n").unwrap();
        let app = joined(root, "node_modules/@scope/app");
        let nested = joined(&app, "node_modules/ms");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(joined(root, "node_modules/ms")).unwrap();
        let graph = json_graph();
        let output = list_json(root, &graph, &json_args());
        let entry = &output["dependencies"]["@scope/app"];
        assert_eq!(entry["path"], app.to_str().unwrap());
        assert_eq!(
            entry["dependencies"]["ms"]["path"],
            joined(root, "node_modules/ms").to_str().unwrap()
        );
        std::fs::create_dir_all(&nested).unwrap();
        let output = list_json(root, &graph, &json_args());
        assert_eq!(
            output["dependencies"]["@scope/app"]["dependencies"]["ms"]["path"],
            nested.to_str().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn json_follows_global_store_entries_unless_lockfile_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            "enableGlobalVirtualStore: true\n",
        )
        .unwrap();
        let store = root.join("node_modules/.aube");
        std::fs::create_dir_all(&store).unwrap();
        for (key, name) in [("@scope+app@1.0.0", "@scope/app"), ("ms@2.1.3", "ms")] {
            let global = root.join("global").join(key);
            std::fs::create_dir_all(global.join("node_modules").join(name)).unwrap();
            std::os::unix::fs::symlink(global, store.join(key)).unwrap();
        }
        let graph = json_graph();
        for lockfile_only in [false, true] {
            let args = ListArgs {
                lockfile_only,
                ..json_args()
            };
            let output = list_json(&root, &graph, &args);
            let expected = if lockfile_only {
                store.clone()
            } else {
                root.join("global")
            };
            let app = &output["dependencies"]["@scope/app"];
            assert_eq!(
                app["path"],
                expected
                    .join("@scope+app@1.0.0/node_modules/@scope/app")
                    .to_str()
                    .unwrap()
            );
            assert_eq!(
                app["dependencies"]["ms"]["path"],
                expected.join("ms@2.1.3/node_modules/ms").to_str().unwrap()
            );
        }
    }

    #[test]
    fn tree_sanitization_scan_detects_formatting_in_dependency_labels() {
        let safe = LockfileGraph {
            packages: BTreeMap::from([(
                "root@1.0.0".to_string(),
                mk_pkg("root", "1.0.0", &[("child", "2.0.0")]),
            )]),
            ..Default::default()
        };
        assert!(!graph_needs_terminal_sanitization(&safe));

        let unsafe_path_graph = LockfileGraph {
            importers: BTreeMap::from([(
                ".".to_string(),
                vec![DirectDep {
                    name: "child".to_string(),
                    dep_path: "child@2.0.0\u{202E}".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some("2.0.0".to_string()),
                }],
            )]),
            ..Default::default()
        };
        assert!(graph_needs_terminal_sanitization(&unsafe_path_graph));

        let unsafe_graph = LockfileGraph {
            packages: BTreeMap::from([(
                "root@1.0.0".to_string(),
                mk_pkg("root", "1.0.0", &[("chi\u{202E}ld", "2.0.0")]),
            )]),
            ..Default::default()
        };
        assert!(graph_needs_terminal_sanitization(&unsafe_graph));
    }
}
