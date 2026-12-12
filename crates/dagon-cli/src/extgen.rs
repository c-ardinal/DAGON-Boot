//! The extension and protection files `dagon gen` writes into
//! `nodes/<id>/dagon/`: `boot_wiring.rs` (MCUs with a DAGON boot stage),
//! one linker fragment per image slot (`memory-<image>-<slot>.x`, MCUs that
//! define their RAM) and the readable `protection.toml`; and, for an MCU
//! with a DAGON boot stage, the node's boot crate in `boot/<id>/` (its own
//! folder: cargo would merge a node crate's `.cargo/config.toml`, made for
//! the app, into a crate below it). Every node's `boot/<id>/` holds
//! `mcu.toml`: the MCU definition its firmware builds from, with the
//! project's overrides applied (`DAGON_BOOT_CRATE` names the folder).
//!
//! dagon.toml:
//!
//! ```toml
//! [extensions]
//! packages = ["extensions/*"]   # folders holding dagon-extension.toml
//! [extensions.nodes.<id>]
//! boot = ["uds-transport"]      # the boot core's chain, in order
//! app = ["uds-transport"]       # the app's (and a hub's relay) chain
//! trusted = [{ id = "hsm-verify", sha256 = "<64 hex digits>" }]
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use dagon_extension::node::{self, Ext, Image, ImagePlan};
use dagon_extension::{gen, Known, Manifest, MANIFEST_FILE};
use dagon_topology::defs::boot_folder::{
    board_file_text, defs_text, mcu_file_text, source_sha256, BOARD_FILE, DEFS_FILE, MCU_FILE,
    RECOVERY_FILE,
};
use dagon_topology::defs::{ImageKind, McuDef, PortKind, Registry};
use dagon_topology::schema::{Node, Role};
use serde::Deserialize;

use crate::paths::contained;

/// The folder of a node holding only what `dagon gen` writes here.
const GENERATED: &str = "dagon";
/// The project folder holding each node's boot crate (`boot/<id>/`), only
/// what `dagon gen` writes there.
pub(crate) const BOOT_CRATES: &str = "boot";
use crate::templates::{write, Written};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trusted {
    pub id: String,
    pub sha256: String,
}

/// One node's chains.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeExtensions {
    #[serde(default)]
    pub boot: Vec<String>,
    #[serde(default)]
    pub app: Vec<String>,
    #[serde(default)]
    pub trusted: Vec<Trusted>,
}

/// `[extensions]` of dagon.toml.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Extensions {
    /// Folders (or `folder/*`) relative to dagon.toml.
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub nodes: BTreeMap<String, NodeExtensions>,
}

/// A manifest found in the project, and the crate that provides it.
struct Found {
    manifest: Manifest,
    /// Package name and library name.
    package: String,
    krate: String,
    /// The package folder.
    dir: PathBuf,
}

/// Package folders `patterns` name: `dir` or `dir/*` (its subfolders).
fn folders(base: &Path, patterns: &[String]) -> Result<Vec<std::path::PathBuf>, String> {
    let mut out = Vec::new();
    for p in patterns {
        match p.strip_suffix("/*") {
            Some(dir) => {
                let dir = contained(base, Path::new(dir))?;
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                let mut found: Vec<_> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                found.sort();
                out.extend(found);
            }
            None => out.push(contained(base, Path::new(p))?),
        }
    }
    Ok(out)
}

/// The package name and library name of the crate in `dir` (`[lib]
/// name`, else the package name with `-` as `_`).
fn names(dir: &Path) -> Result<(String, String), String> {
    let path = dir.join("Cargo.toml");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let t: toml::Table = text
        .parse()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let package = t
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .ok_or_else(|| format!("{}: no package name", path.display()))?;
    let lib = t
        .get("lib")
        .and_then(|l| l.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or(package);
    Ok((package.to_string(), gen::lib_name(lib)))
}

fn discover(base: &Path, cfg: &Extensions, known: &Known) -> Result<Vec<Found>, String> {
    let mut out: Vec<Found> = Vec::new();
    for dir in folders(base, &cfg.packages)? {
        let path = dir.join(MANIFEST_FILE);
        if !path.is_file() {
            continue;
        }
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let manifest = Manifest::parse(&text, &path.display().to_string(), known)
            .map_err(|e| e.to_string())?;
        if out.iter().any(|f| f.manifest.id == manifest.id) {
            return Err(format!(
                "extension {} is defined twice in the project",
                manifest.id
            ));
        }
        let (package, krate) = names(&dir)?;
        out.push(Found {
            package,
            krate,
            manifest,
            dir,
        });
    }
    Ok(out)
}

fn chain<'a>(
    found: &'a [Found],
    ids: &[String],
    trusted: &[Trusted],
) -> Result<Vec<Ext<'a>>, String> {
    ids.iter()
        .map(|id| {
            let f = found.iter().find(|f| &f.manifest.id == id).ok_or_else(|| {
                format!("extension {id} is in no folder of [extensions] packages")
            })?;
            let sha256 = trusted
                .iter()
                .find(|t| &t.id == id)
                .map(|t| t.sha256.to_lowercase());
            if let Some(want) = &sha256 {
                let got = source_sha256(&f.dir)?;
                if &got != want {
                    return Err(format!(
                        "trusted extension {id}: its source hashes to {got}; dagon.toml declares {want}                          (declare the new hash once this source is the one to trust)"
                    ));
                }
            }
            Ok(Ext {
                manifest: &f.manifest,
                krate: f.krate.clone(),
                sha256,
            })
        })
        .collect()
}

/// The boot core runs the extensions of its chain privileged: only those
/// whose manifest says `trusted = true` and that dagon.toml declares
/// trusted with their source hash.
fn boot_trusted(exts: &[Ext<'_>], node: &str) -> Result<(), String> {
    match exts
        .iter()
        .find(|e| !e.manifest.trusted || e.sha256.is_none())
    {
        Some(e) => Err(format!(
            "boot extension {} is not trusted: the boot core runs an extension only when its manifest says \
             trusted = true and [extensions.nodes.{node}] trusted lists it with its source SHA-256",
            e.manifest.id
        )),
        None => Ok(()),
    }
}

/// The boot crate of node `n` (`nodes/<id>/dagon/`): its MCU's boot core
/// template with the node's identity, its trusted extensions as
/// dependencies and as `[package.metadata.dagon.boot]` (read by the boot
/// stages' builds, `dagon_topology::defs::boot_folder`).
fn boot_crate(
    n: &Node,
    board: Option<&str>,
    exts: &[Ext<'_>],
    found: &[Found],
    p: &ProjectRef<'_>,
    mine: &DeveloperFields,
) -> Result<Files, String> {
    let root = crate::dagonsrc::root(p.src, p.base)?;
    let template = crate::templates::boot_template(&root, &n.mcu)
        .ok_or_else(|| format!("the DAGON source has no boot core template for {}", n.mcu))?;
    let up = "../../";
    let mut deps = Vec::new();
    let mut meta = format!(
        "[package.metadata.dagon.boot]\nnode = {:?}\nmcu = {:?}\n{}project = \"{up}{}\"\n",
        n.id,
        n.mcu,
        board.map_or(String::new(), |b| format!("board = {b:?}\n")),
        p.config
    );
    for e in exts {
        let f = found
            .iter()
            .find(|f| f.manifest.id == e.manifest.id)
            .expect("chain() found it");
        let base =
            std::fs::canonicalize(p.base).map_err(|e| format!("{}: {e}", p.base.display()))?;
        let rel = f
            .dir
            .strip_prefix(&base)
            .or_else(|_| f.dir.strip_prefix(p.base))
            .map_err(|_| format!("{}: outside the project", f.dir.display()))?;
        let rel = format!("{up}{}", crate::paths::forward_path(rel));
        deps.push(format!("{} = {{ path = {rel:?} }}", f.package));
        meta.push_str(&format!(
            "\n[[package.metadata.dagon.boot.trusted]]\nid = {:?}\npath = {rel:?}\nsha256 = {:?}\n",
            e.manifest.id,
            e.sha256.as_deref().unwrap_or_default()
        ));
    }
    let tag = n.tag.escape_debug().to_string();
    template
        .into_iter()
        .map(|(rel, text)| {
            let text = crate::templates::render_deps(&text, p.src, p.base)?
                .replace("{{boot_extensions}}", &deps.join("\n"))
                .replace("{{boot_metadata}}", meta.trim_end())
                .replace("{{node}}", &n.id)
                .replace("{{tag}}", &tag);
            let path = format!("{BOOT_CRATES}/{}/{rel}", n.id);
            let text = match rel.as_str() {
                "Cargo.toml" => keep_developer_fields(text, mine)?,
                _ => text,
            };
            Ok((path, text))
        })
        .collect()
}

/// The `[package]` fields of a boot crate's Cargo.toml that are the
/// developer's: gen writes the template's value once and keeps theirs from
/// then on (the template's header says so). The version is the boot core's
/// (crate::srcver); a node writes a boot core whose version differs from
/// the one it runs.
const DEVELOPER_FIELDS: [&str; 1] = ["version"];

/// The [`DEVELOPER_FIELDS`] a boot crate's Cargo.toml has, as values.
type DeveloperFields = Vec<(&'static str, toml_edit::Value)>;

/// The [`DEVELOPER_FIELDS`] of node `id`'s boot crate manifest gen wrote
/// before (none when there is none yet). A manifest gen cannot read or
/// parse holds the developer's values: gen stops with the reason and
/// leaves it as it is.
fn developer_fields(base: &Path, id: &str) -> Result<DeveloperFields, String> {
    let rel = format!("{BOOT_CRATES}/{id}/Cargo.toml");
    let path = contained(base, Path::new(&rel))?;
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "{rel}: cannot read it ({e}); dagon gen keeps the version you set there, \
                 so it stops and leaves the file as it is"
            ))
        }
    };
    let doc: toml_edit::DocumentMut = text.parse().map_err(|e| {
        format!(
            "{rel} does not parse ({e}); dagon gen keeps the version you set there, \
             so it stops and leaves the file as it is: correct it, or remove it to \
             start again from the template"
        )
    })?;
    let package = doc.get("package");
    Ok(DEVELOPER_FIELDS
        .iter()
        .filter_map(|k| {
            let v = package.and_then(|p| p.get(k))?.as_value()?;
            Some((*k, v.clone()))
        })
        .collect())
}

/// `rendered` (the boot crate manifest gen makes) with the developer's
/// fields `mine`; its line endings as rendered.
fn keep_developer_fields(rendered: String, mine: &DeveloperFields) -> Result<String, String> {
    if mine.is_empty() {
        return Ok(rendered);
    }
    let mut doc: toml_edit::DocumentMut = rendered
        .parse()
        .map_err(|e| format!("the boot crate manifest from the boot core template: {e}"))?;
    for (k, v) in mine {
        doc["package"][*k] = toml_edit::Item::Value(v.clone());
    }
    Ok(crate::srcver::line_endings_of(&rendered, doc.to_string()))
}

/// Where the project's DAGON crates come from and where it is.
pub struct ProjectRef<'a> {
    pub base: &'a Path,
    /// dagon.toml's file name in `base`.
    pub config: &'a str,
    pub src: &'a crate::config::DagonSource,
    /// Check each boot crate's dependency graph with cargo and write its
    /// stamp ([`boot_graph_stamp`]); off only in tests that do not run
    /// cargo.
    pub check_boot_graph: bool,
    /// A node's I2C target address from the topology, for its boot wiring.
    pub link_addr: &'a dyn Fn(&str) -> Option<u8>,
    /// The nodes a node recovers through their ROM loaders, from the
    /// topology.
    pub recovery: &'a dyn Fn(&str) -> Vec<dagon_topology::RecoveryTarget>,
}

/// The host check of node `id`'s boot crate (`boot/<id>/`): cargo
/// resolves its whole graph (every feature, every target; `--locked` once
/// its Cargo.lock exists, else cargo writes it; the crate's own lock entry
/// first takes the version its Cargo.toml says), every package built into
/// it must pass [`BootFolder::check_graph`], and the stamp of its inputs
/// is returned for `boot/<id>/graph.stamp`, which the boot core's build
/// requires. All features and all targets make the checked graph a
/// superset of any one build of it. A lock that lacks what the crate now
/// needs (the DAGON tree it builds from added a dependency) is brought up
/// to it, every locked version kept: gen writes this crate, and the check
/// covers the graph the new lock gives. The bool says the lock changed.
fn boot_graph_stamp(
    p: &ProjectRef<'_>,
    id: &str,
    mcu: &str,
) -> Result<(String, String, bool), String> {
    use dagon_topology::defs::boot_folder::{stamp_text, BootFolder, STAMP_FILE};
    let rel = format!("{BOOT_CRATES}/{id}");
    let dir = contained(p.base, Path::new(&rel))?;
    let f = BootFolder::read(&dir)?;
    crate::srcver::lock_own_version(&dir)?;
    let metadata = |locked: bool| {
        let mut cmd = std::process::Command::new("cargo");
        for k in crate::childenv::secret_env() {
            cmd.env_remove(k);
        }
        crate::childenv::plain_output(&mut cmd);
        cmd.args(["metadata", "--format-version", "1", "--all-features"])
            .arg("--manifest-path")
            .arg(dir.join("Cargo.toml"))
            .current_dir(&dir);
        if locked {
            cmd.arg("--locked");
        }
        cmd.output().map_err(|e| format!("cannot run cargo: {e}"))
    };
    let mut out = metadata(dir.join("Cargo.lock").is_file())?;
    let stale = !out.status.success()
        && crate::srcver::lock_is_stale(&String::from_utf8_lossy(&out.stderr));
    if stale {
        out = metadata(false)?;
    }
    if !out.status.success() {
        return Err(format!(
            "cargo metadata: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let metadata: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))?;
    let own = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|x| x["metadata"]["dagon"]["bootcore"] == mcu)
        .and_then(|x| x["name"].as_str())
        .ok_or_else(|| format!("the boot crate links no boot core library for {mcu}"))?
        .to_string();
    let lock = match std::fs::read_to_string(dir.join("Cargo.lock")) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("cannot read {rel}/Cargo.lock: {e}")),
    };
    let root = crate::dagonsrc::root(p.src, p.base)?;
    f.check_graph(&metadata, &lock, &own, &root)?;
    Ok((
        format!("{rel}/{STAMP_FILE}"),
        stamp_text(&f.stamp()?),
        stale,
    ))
}

fn has_boot_stage(def: &McuDef) -> bool {
    def.port == PortKind::SelfBoot && def.slots.iter().any(|s| s.image == ImageKind::Bootcore)
}

/// Files as (project-relative path, text).
type Files = Vec<(String, String)>;

/// The files of node `n`, and notes for the user; `Err` names why its set
/// of extensions cannot be generated.
fn plan_files(
    reg: &Registry,
    n: &Node,
    mine: &NodeExtensions,
    found: &[Found],
    known: &Known,
    p: &ProjectRef<'_>,
    fields: &DeveloperFields,
) -> Result<(Files, Vec<String>), String> {
    let def = reg
        .mcu(&n.mcu)
        .ok_or_else(|| format!("unknown MCU {}", n.mcu))?;
    let board = n.board.as_deref().and_then(|b| reg.board(b));
    let mut plans: Vec<ImagePlan<'_>> = Vec::new();
    let mut files = Vec::new();
    // A standalone boot core (a binary the definition's part builds as it
    // is) takes no boot crate and no extensions.
    let standalone = has_boot_stage(def)
        && crate::templates::standalone_boot_core(&crate::dagonsrc::root(p.src, p.base)?, &n.mcu);
    if standalone && !mine.boot.is_empty() {
        return Err(format!(
            "the boot core of {} on port {} is a standalone package, so boot extensions cannot run there",
            def.id,
            def.port.as_str()
        ));
    }
    if has_boot_stage(def) && !standalone {
        let exts = chain(found, &mine.boot, &mine.trusted)?;
        boot_trusted(&exts, &n.id)?;
        files.extend(boot_crate(n, n.board.as_deref(), &exts, found, p, fields)?);
        plans.push(node::plan(def, board, Image::Bootcore, exts, known)?);
    } else if !mine.boot.is_empty() {
        return Err(format!(
            "{} has no DAGON boot stage (its vendor's second stage starts the app), so boot extensions cannot run there",
            def.id
        ));
    }
    let relay = n.role == Role::Coordinator;
    plans.push(node::plan(
        def,
        board,
        Image::App { relay },
        chain(found, &mine.app, &mine.trusted)?,
        known,
    )?);
    let dir = format!("nodes/{}/{GENERATED}", n.id);
    let link_addr = (p.link_addr)(&n.id);
    let mut notes = Vec::new();
    for p in &plans {
        if p.image == Image::Bootcore {
            files.push((
                format!("{dir}/boot_wiring.rs"),
                gen::boot_wiring(&n.id, def, board, link_addr, p, known)?,
            ));
        }
        for (slot, space) in &p.memory {
            let slot_name = format!("{slot:?}").to_lowercase();
            files.push((
                format!("{dir}/memory-{}-{slot_name}.x", p.image.name()),
                gen::linker_fragment(&n.id, def, p, *slot, space),
            ));
        }
        notes.extend(p.notes.iter().map(|x| format!("note: {}: {x}", n.id)));
    }
    files.push((
        format!("{dir}/protection.toml"),
        gen::protection_map(&n.id, def, &plans),
    ));
    // The definitions the node's firmware builds from: the app's, and the
    // boot core's and stage0's where the MCU has them; the board package's
    // for a node with a board. Their hashes tie every build to this run.
    let mcu = mcu_file_text(reg, &n.mcu).ok_or_else(|| format!("unknown MCU {}", n.mcu))?;
    let mut defs = vec![(MCU_FILE, mcu)];
    if let Some(b) = n.board.as_deref() {
        let text = board_file_text(reg, b).ok_or_else(|| format!("unknown board {b}"))?;
        defs.push((BOARD_FILE, text));
    }
    // The nodes it recovers, for a node that recovers any: its relay's
    // build takes each ROM loader's link, address and lines from the list.
    let targets = (p.recovery)(&n.id);
    if !targets.is_empty() {
        defs.push((RECOVERY_FILE, dagon_topology::recovery_file_text(&targets)));
    }
    let named: Vec<(&str, &str)> = defs.iter().map(|(f, t)| (*f, t.as_str())).collect();
    let hashes = defs_text(&named);
    for (f, text) in defs {
        files.push((format!("{BOOT_CRATES}/{}/{f}", n.id), text));
    }
    files.push((format!("{BOOT_CRATES}/{}/{DEFS_FILE}", n.id), hashes));
    Ok((files, notes))
}

/// The mark every file `dagon gen` writes here carries in its first line.
const MARK: &str = "Generated by `dagon gen`";

/// Whether `path` starts with gen's mark (only such files are removed).
fn generated(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| t.lines().next().map(|l| l.contains(MARK)))
        .unwrap_or(false)
}

/// Removes every file in node `id`'s generated folder that this run did
/// not write (`keep`, project-relative paths) and that carries gen's mark,
/// so no build reads a map, fragment or wiring an earlier run left;
/// returns the lines reporting each removal and each unmarked file kept.
/// Callers have checked the folder is no link ([`linked`]).
fn prune(base: &Path, rel: &str, keep: &[String]) -> Result<Vec<String>, String> {
    let dir = contained(base, Path::new(&rel))?;
    let mut names = Vec::new();
    files_in(&dir, "", &mut names);
    names.retain(|n| !keep.contains(&format!("{rel}/{n}")));
    names.sort();
    let mut out = Vec::new();
    for name in names {
        // The hashes carry no mark (one line per file); gen owns them by name.
        let hashes = rel.starts_with(&format!("{BOOT_CRATES}/")) && name == DEFS_FILE;
        if !hashes && !generated(&dir.join(&name)) {
            out.push(format!(
                "{:<10} {rel}/{name} (not written by dagon gen)",
                "kept"
            ));
            continue;
        }
        crate::genfs::remove(base, &crate::genfs::Rel::new(format!("{rel}/{name}"))?)?;
        out.push(format!("{:<10} {rel}/{name}", "removed"));
    }
    Ok(out)
}

/// The files under `dir` (`rel/`-prefixed, `/`-separated), leaving out
/// the boot crate's build output (`target/`) and the lock file cargo
/// writes (`Cargo.lock`, not gen's: it carries no mark and is kept).
fn files_in(dir: &Path, rel: &str, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let r = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        match e.file_type() {
            Ok(t) if t.is_file() && name != "Cargo.lock" => out.push(r),
            Ok(t) if t.is_dir() && name != "target" => files_in(&e.path(), &r, out),
            _ => {}
        }
    }
}

/// Writes the extension files of the nodes `only` names (all when
/// empty) and removes whatever else their generated folders hold; nodes
/// in `failed` (their crates were not generated) keep no generated files.
/// Returns gen's report lines (written, skipped with the refusal, removed,
/// notes).
pub fn write_nodes(
    reg: &Registry,
    p: &ProjectRef<'_>,
    nodes: &[Node],
    only: &[String],
    failed: &[String],
    cfg: &Extensions,
) -> Result<Vec<String>, String> {
    if let Some(id) = cfg
        .nodes
        .keys()
        .find(|id| !nodes.iter().any(|n| &n.id == *id))
    {
        return Err(format!(
            "[extensions.nodes.{id}]: no such node in the topology"
        ));
    }
    let base = p.base;
    let known = Known::dagon();
    let found = discover(base, cfg, &known)?;
    let none = NodeExtensions::default();
    let mut lines = Vec::new();
    for n in nodes
        .iter()
        .filter(|n| only.is_empty() || only.contains(&n.id))
    {
        let mine = cfg.nodes.get(&n.id).unwrap_or(&none);
        let folders = [
            format!("nodes/{}/{GENERATED}", n.id),
            format!("{BOOT_CRATES}/{}", n.id),
        ];
        let mut linked = None;
        for f in &folders {
            if let Some(link) = crate::genfs::link_in(base, &crate::genfs::Rel::new(f)?) {
                linked.get_or_insert((f, link));
            }
        }
        if let Some((f, link)) = linked {
            // A node whose crate gen skipped is already reported.
            if failed.contains(&n.id) {
                continue;
            }
            lines.push(format!(
                "skipped    {f}: {}",
                crate::genfs::link_reason(&link)
            ));
            continue;
        }
        // Read first: an error stops gen before any file of the node changes.
        let fields = developer_fields(base, &n.id)?;
        let mut written: Vec<Written> = Vec::new();
        let mut planned = false;
        if !failed.contains(&n.id) {
            match plan_files(reg, n, mine, &found, &known, p, &fields) {
                Ok((files, notes)) => {
                    planned = true;
                    let manifest = format!("{BOOT_CRATES}/{}/Cargo.toml", n.id);
                    let boot = files.iter().any(|(rel, _)| *rel == manifest);
                    for (rel, text) in files {
                        write(base, &rel, &text, true, &mut written)?;
                    }
                    if boot {
                        let root = crate::dagonsrc::root(p.src, base)?;
                        if let Some(package) = crate::templates::boot_package(&root, &n.mcu) {
                            crate::templates::seed_lock(
                                base,
                                &format!("{BOOT_CRATES}/{}", n.id),
                                &package,
                                &mut written,
                            )?;
                        }
                    }
                    if boot && p.check_boot_graph {
                        match boot_graph_stamp(p, &n.id, &n.mcu) {
                            Ok((rel, text, relocked)) => {
                                if relocked {
                                    lines.push(format!(
                                        "{:<10} {BOOT_CRATES}/{}/Cargo.lock (what the crate now \
                                         needs added; every locked version kept)",
                                        "updated", n.id
                                    ));
                                }
                                write(base, &rel, &text, true, &mut written)?
                            }
                            Err(why) => lines.push(format!(
                                "skipped    {BOOT_CRATES}/{}/graph.stamp: {why}",
                                n.id
                            )),
                        }
                    }
                    lines.extend(
                        written
                            .iter()
                            .map(|w| format!("{:<10} {}", w.action, w.path)),
                    );
                    lines.extend(notes);
                }
                Err(why) => lines.push(format!("skipped    nodes/{}/{GENERATED}: {why}", n.id)),
            }
        }
        let mut keep: Vec<String> = written.into_iter().map(|w| w.path).collect();
        // A node not generated this time keeps the developer's fields.
        let manifest = format!("{BOOT_CRATES}/{}/Cargo.toml", n.id);
        if !planned && !fields.is_empty() {
            lines.push(format!("{:<10} {manifest} (its version is yours)", "kept"));
            keep.push(manifest);
        }
        for f in &folders {
            lines.extend(prune(base, f, &keep)?);
        }
    }
    Ok(lines)
}

#[cfg(test)]
// Tests set up and inspect project folders directly.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn node(id: &str, mcu: &str, board: &str, role: &str) -> Node {
        serde_json::from_value(serde_json::json!({
            "id": id, "mcu": mcu, "board": board, "role": role, "port": "self-boot", "tag": id,
        }))
        .unwrap()
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dagon-extgen-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // An untrusted logger (app chains) and a trusted boot observer.
        for (dir, package, manifest) in [
            (
                "logger",
                "boot-logger",
                "format = 1\nid = \"logger\"\nlayers = [\"boot\", \"app\"]\nobserves = [\"boot.*\"]\n\
                 [limits]\nmax_run_us = 500\nstack_bytes = 512\nram_bytes = 256\ntext_bytes = 2048\n",
            ),
            (
                "show",
                "boot-show",
                "format = 1\nid = \"show\"\nlayers = [\"boot\"]\nobserves = [\"boot.*\"]\ntrusted = true\n\
                 [limits]\nmax_run_us = 2000\n",
            ),
        ] {
            let e = d.join("extensions").join(dir);
            std::fs::create_dir_all(e.join("src")).unwrap();
            std::fs::write(
                e.join("Cargo.toml"),
                format!("[package]\nname = {package:?}\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            std::fs::write(e.join("src/lib.rs"), "#![no_std]\n").unwrap();
            std::fs::write(e.join(MANIFEST_FILE), manifest).unwrap();
        }
        d
    }

    /// The DAGON source these tests take the boot core templates from.
    fn dagon_src() -> crate::config::DagonSource {
        crate::config::DagonSource {
            path: Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")),
            ..Default::default()
        }
    }

    fn write(
        base: &Path,
        nodes: &[Node],
        only: &[String],
        failed: &[String],
        cfg: &Extensions,
    ) -> Result<Vec<String>, String> {
        let src = dagon_src();
        let p = ProjectRef {
            base,
            config: "dagon.toml",
            src: &src,
            check_boot_graph: false,
            link_addr: &|_| None,
            recovery: &|_| Vec::new(),
        };
        write_nodes(Registry::builtin(), &p, nodes, only, failed, cfg)
    }

    /// Node seg's chains: `boot` and `app`; `show` is declared trusted
    /// with the hash of its source as it is now.
    fn cfg_with(base: &Path, boot: &[&str], app: &[&str]) -> Extensions {
        let mut nodes = BTreeMap::new();
        let sha256 = source_sha256(&base.join("extensions/show")).unwrap();
        nodes.insert(
            "seg".to_string(),
            NodeExtensions {
                boot: boot.iter().map(|s| s.to_string()).collect(),
                app: app.iter().map(|s| s.to_string()).collect(),
                trusted: vec![Trusted {
                    id: "show".into(),
                    sha256,
                }],
            },
        );
        Extensions {
            packages: vec!["extensions/*".into()],
            nodes,
        }
    }

    fn cfg(base: &Path, boot: &[&str]) -> Extensions {
        cfg_with(base, boot, &[])
    }

    /// Every node's folder gets the definitions its firmware builds from:
    /// its MCU's and, for a node with a board, its board's, each as the
    /// project resolves it, and `defs.sha256` with one line per file
    /// written. A node without a board has no `board.toml` and no board
    /// line; a node that no longer names its board loses its `board.toml`.
    #[test]
    fn gen_writes_each_node_s_definitions_and_their_hashes() {
        use dagon_topology::defs::boot_folder::{
            board_file_text, check_defs, defs_text, BOARD_FILE, DEFS_FILE,
        };
        let base = scratch("defs");
        let reg = Registry::builtin();
        let lone = || {
            serde_json::from_value::<Node>(serde_json::json!({
                "id": "lone", "mcu": "rp2040", "role": "node", "port": "self-boot", "tag": "lone",
            }))
            .unwrap()
        };
        let nodes = [node("seg", "stm32f401re", "nucleo-f401re", "node"), lone()];
        let cfg = Extensions::default();
        write(&base, &nodes, &[], &[], &cfg).unwrap();
        let read = |rel: &str| std::fs::read_to_string(base.join(rel)).ok();
        let mcu = mcu_file_text(reg, "stm32f401re").unwrap();
        let board = board_file_text(reg, "nucleo-f401re").unwrap();
        assert_eq!(read("boot/seg/board.toml").as_ref(), Some(&board));
        assert_eq!(
            read(&format!("boot/seg/{DEFS_FILE}")),
            Some(defs_text(&[(MCU_FILE, &mcu), (BOARD_FILE, &board)]))
        );
        check_defs(&base.join("boot/seg")).unwrap();
        let mcu = mcu_file_text(reg, "rp2040").unwrap();
        assert_eq!(read("boot/lone/board.toml"), None);
        assert_eq!(
            read(&format!("boot/lone/{DEFS_FILE}")),
            Some(defs_text(&[(MCU_FILE, &mcu)]))
        );
        // seg no longer names its board.
        let mut seg = node("seg", "stm32f401re", "nucleo-f401re", "node");
        seg.board = None;
        let lines = write(&base, &[seg, lone()], &[], &[], &cfg).unwrap();
        assert_eq!(read("boot/seg/board.toml"), None, "{lines:?}");
        let mcu = mcu_file_text(reg, "stm32f401re").unwrap();
        assert_eq!(
            read(&format!("boot/seg/{DEFS_FILE}")),
            Some(defs_text(&[(MCU_FILE, &mcu)]))
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A relay's boot folder lists the nodes it recovers, each with its
    /// ROM loader's address as the project resolves it and the lines the
    /// topology names, listed in `defs.sha256`; the relay's build
    /// generates its recovery targets from the list. A relay with no ROM
    /// link has no list and no target.
    #[test]
    fn a_relays_boot_folder_lists_the_nodes_it_recovers() {
        use dagon_topology::defs::boot_folder::{check_defs, recovery_targets_of, RECOVERY_FILE};
        use dagon_topology::defs::Source;
        let base = scratch("recovery");
        let over = base.join("over.toml");
        let moved = "format = 1\n\n[mcu_override.stm32f401re.rom_i2c]\naddr = 0x3B\n";
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(&over, moved).unwrap();
        let reg = Registry::load(&[Source::Project(&over)]).unwrap();
        let src = dagon_src();
        let gen = |yaml: &str| {
            let t = dagon_topology::parse_str(yaml).unwrap();
            let p = ProjectRef {
                base: &base,
                config: "dagon.toml",
                src: &src,
                check_boot_graph: false,
                link_addr: &|_| None,
                recovery: &|id| dagon_topology::recovery_targets(&reg, &t, id),
            };
            write_nodes(&reg, &p, &t.nodes, &[], &[], &Extensions::default()).unwrap()
        };
        let hub = base.join("boot/hub");
        let some = "dagon_port::RecoveryTargetDef { link: 1, rom_addr: 0x3b, \
                    nrst: Some(18), boot: Some(28) },\n";
        let none = "pub const RECOVERY_TARGETS: [dagon_port::RecoveryTargetDef; 0] = [\n];\n";

        let lines = gen(crate::scaffold::SAMPLE);
        check_defs(&hub).unwrap();
        let text = std::fs::read_to_string(hub.join(RECOVERY_FILE)).unwrap();
        assert!(
            text.contains(
                "nodes = [\"seg\"]\nport = \"i2c0\"\nrom_addr = 0x3b\nnrst = 18\nboot = 28\n"
            ),
            "{text}"
        );
        let rs = recovery_targets_of(&hub);
        assert!(rs.contains(some), "{rs} {lines:?}");
        assert!(!base.join("boot/seg").join(RECOVERY_FILE).exists());
        assert!(recovery_targets_of(&base.join("boot/seg")).contains(none));

        // The hub's I2C link no longer enters a ROM loader.
        gen(&crate::scaffold::SAMPLE.replace("      rom_entry: stm32-i2c-rom\n", ""));
        check_defs(&hub).unwrap();
        assert!(!hub.join(RECOVERY_FILE).exists());
        assert!(recovery_targets_of(&hub).contains(none));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn gen_writes_the_boot_crate_wiring_fragments_and_the_map_per_node() {
        let base = scratch("ok");
        let nodes = [
            node("seg", "stm32f401re", "nucleo-f401re", "node"),
            node(
                "hub",
                "rp2040",
                "waveshare-rp2040-touch-lcd-1.28",
                "coordinator",
            ),
            node("watch", "esp32s3", "m5stopwatch", "node"),
        ];
        let cfg = cfg_with(&base, &["show"], &["logger"]);
        let lines = write(&base, &nodes, &[], &[], &cfg).unwrap();
        let has = |p: &str| lines.iter().any(|l| l.ends_with(p));
        for p in [
            "nodes/seg/dagon/boot_wiring.rs",
            "boot/seg/Cargo.toml",
            "boot/seg/boot.rs",
            "boot/seg/.cargo/config.toml",
            "nodes/seg/dagon/memory-boot-a.x",
            "nodes/seg/dagon/memory-app-a.x",
            "nodes/seg/dagon/memory-app-b.x",
            "nodes/seg/dagon/protection.toml",
            "nodes/hub/dagon/boot_wiring.rs",
            "boot/hub/Cargo.toml",
            "nodes/hub/dagon/memory-boot-b.x",
            "nodes/watch/dagon/protection.toml",
        ] {
            assert!(has(p), "{p}: {lines:?}");
        }
        // Every node's firmware builds from its MCU definition as the
        // project resolves it, in the folder DAGON_BOOT_CRATE names.
        let reg = Registry::builtin();
        for (id, mcu) in [
            ("seg", "stm32f401re"),
            ("hub", "rp2040"),
            ("watch", "esp32s3"),
        ] {
            let rel = format!("boot/{id}/mcu.toml");
            assert!(has(&rel), "{rel}: {lines:?}");
            let text = std::fs::read_to_string(base.join(&rel)).unwrap();
            assert_eq!(Some(text), mcu_file_text(reg, mcu), "{rel}");
        }
        // No boot stage, no RAM in the definition: no boot crate, no
        // wiring, no fragments.
        assert!(!has("nodes/watch/dagon/boot_wiring.rs"));
        assert!(!lines.iter().any(|l| l.contains("boot/watch")
            && !["mcu.toml", "board.toml", "defs.sha256"]
                .iter()
                .any(|f| l.ends_with(&format!("boot/watch/{f}")))));
        assert!(!lines
            .iter()
            .any(|l| l.contains("nodes/watch/dagon/memory-")));
        let wiring = std::fs::read_to_string(base.join("nodes/seg/dagon/boot_wiring.rs")).unwrap();
        assert!(
            wiring.contains("dagon_events::Chain<boot_show::DagonExtension, dagon_events::Nop>"),
            "{wiring}"
        );
        assert!(
            wiring.contains(
                "dagon_events::BootExtension::new(2000, &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0xf0]), // boot.*"
            ),
            "{wiring}"
        );
        // The trusted extension runs in DAGON's regions: no map at boot; the
        // app's sandboxed logger has its regions.
        let x = std::fs::read_to_string(base.join("nodes/seg/dagon/memory-boot-a.x")).unwrap();
        assert!(!x.contains("EXT0_TEXT"), "{x}");
        let x = std::fs::read_to_string(base.join("nodes/seg/dagon/memory-app-a.x")).unwrap();
        assert!(x.contains("EXT0_TEXT"), "{x}");
        // The boot crate names the node, its board and the trusted
        // extension as the boot stages' builds read them, and links it.
        let toml = std::fs::read_to_string(base.join("boot/seg/Cargo.toml")).unwrap();
        assert!(toml.starts_with("# Generated by `dagon gen`"), "{toml}");
        assert!(toml.contains("no-confirm = ["), "{toml}");
        assert!(
            toml.contains("boot-show = { path = \"../../extensions/show\" }"),
            "{toml}"
        );
        assert!(
            toml.contains("dagon-stm32f401re-bootcore = { path = "),
            "{toml}"
        );
        let f =
            dagon_topology::defs::boot_folder::BootFolder::read(&base.join("boot/seg")).unwrap();
        assert_eq!(
            (
                f.meta.node.as_str(),
                f.meta.mcu.as_str(),
                f.meta.board.as_deref()
            ),
            ("seg", "stm32f401re", Some("nucleo-f401re"))
        );
        assert_eq!(f.meta.trusted.len(), 1);
        assert!(f.project().unwrap().ends_with("dagon.toml"));
        f.check_hashes().unwrap();
        let config = std::fs::read_to_string(base.join("boot/seg/.cargo/config.toml")).unwrap();
        assert!(config.contains("DAGON_TARGET_TAG = \"seg\""), "{config}");
        assert!(config.contains("DAGON_BOOT_CRATE"), "{config}");
        // A file of an earlier run this run does not write (a slot the MCU
        // no longer has) is removed; the rest stay as written, and what
        // cargo writes into the boot crate is never touched.
        std::fs::write(
            base.join("nodes/seg/dagon/memory-app-c.x"),
            "/* Generated by `dagon gen` for an earlier slot. */
",
        )
        .unwrap();
        std::fs::create_dir_all(base.join("boot/seg/target")).unwrap();
        std::fs::write(
            base.join("boot/seg/target/x"),
            "# Generated by `dagon gen`\n",
        )
        .unwrap();
        std::fs::write(base.join("boot/seg/Cargo.lock"), "lock\n").unwrap();
        let again = write(&base, &nodes, &["seg".into()], &[], &cfg).unwrap();
        assert!(
            again.contains(&"removed    nodes/seg/dagon/memory-app-c.x".to_string()),
            "{again:?}"
        );
        assert!(!base.join("nodes/seg/dagon/memory-app-c.x").exists());
        assert!(base.join("boot/seg/target/x").exists());
        assert!(base.join("boot/seg/Cargo.lock").exists());
        // A node whose crate gen skipped keeps no generated file but its
        // boot manifest, whose version is the developer's.
        let gone = write(&base, &nodes, &["hub".into()], &["hub".into()], &cfg).unwrap();
        assert!(
            gone.iter()
                .all(|l| l.starts_with("removed    nodes/hub/dagon/")
                    || l.starts_with("removed    boot/hub/")
                    || l.starts_with("kept       boot/hub/Cargo.toml")),
            "{gone:?}"
        );
        assert!(base.join("boot/hub/Cargo.toml").is_file());
        assert!(gone.iter().any(|l| l.ends_with("boot_wiring.rs")));
        assert!(gone.iter().any(|l| l.ends_with(".cargo/config.toml")));
        assert!(!base.join("nodes/hub/dagon/protection.toml").exists());
        assert!(base.join("nodes/seg/dagon/protection.toml").exists());
        // Unchanged on a second run.
        let again = write(&base, &nodes, &["seg".into()], &[], &cfg).unwrap();
        assert!(
            again.iter().all(|l| l.starts_with("unchanged")),
            "{again:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// gen checks the boot crate's resolved graph with cargo and writes
    /// the stamp the boot core's build requires; a later change to a
    /// trusted extension makes it stale until gen runs again.
    #[test]
    fn gen_checks_the_boot_graph_and_stamps_it() {
        use dagon_topology::defs::boot_folder::BootFolder;
        let base = scratch("stamp");
        let hub = [node(
            "hub",
            "rp2040",
            "waveshare-rp2040-touch-lcd-1.28",
            "coordinator",
        )];
        let mut cfg = cfg_with(&base, &["show"], &[]);
        let mine = cfg.nodes.remove("seg").unwrap();
        cfg.nodes.insert("hub".into(), mine);
        let src = dagon_src();
        let p = ProjectRef {
            base: &base,
            config: "dagon.toml",
            src: &src,
            check_boot_graph: true,
            link_addr: &|_| None,
            recovery: &|_| Vec::new(),
        };
        let lines = write_nodes(Registry::builtin(), &p, &hub, &[], &[], &cfg).unwrap();
        assert!(
            lines.iter().any(|l| l.ends_with("boot/hub/graph.stamp")),
            "{lines:?}"
        );
        let f = BootFolder::read(&base.join("boot/hub")).unwrap();
        f.verify_stamp().unwrap();
        // The crate started from its boot core package's lock: every
        // registry package both name is at the package's version.
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("created    boot/hub/Cargo.lock")),
            "{lines:?}"
        );
        let registry = |text: &str| -> Vec<(String, String)> {
            let doc: toml::Value = toml::from_str(text).unwrap();
            doc["package"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p.get("source").is_some())
                .map(|p| {
                    let s = |k: &str| p[k].as_str().unwrap().to_string();
                    (s("name"), s("version"))
                })
                .collect()
        };
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let package = crate::templates::boot_package(&root, "rp2040").unwrap();
        let pinned = registry(&std::fs::read_to_string(package.join("Cargo.lock")).unwrap());
        let built = registry(&std::fs::read_to_string(base.join("boot/hub/Cargo.lock")).unwrap());
        assert!(!built.is_empty());
        for (name, version) in &built {
            let same: Vec<_> = pinned.iter().filter(|(n, _)| n == name).collect();
            assert!(
                same.is_empty() || same.iter().any(|(_, v)| v == version),
                "{name} {version} moved from {same:?}"
            );
        }
        // A dependency the DAGON tree added since the lock was written (a
        // path package's entry missing): gen adds it and stamps again,
        // where `--locked` alone stopped.
        let lock = base.join("boot/hub/Cargo.lock");
        let text = std::fs::read_to_string(&lock).unwrap();
        let blocks: Vec<&str> = text.split("\n[[package]]\n").collect();
        let path_dep = blocks
            .iter()
            .skip(2)
            .position(|b| !b.contains("source = "))
            .expect("a path package besides the crate itself")
            + 2;
        let fewer: Vec<&str> = blocks
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != path_dep)
            .map(|(_, b)| *b)
            .collect();
        std::fs::write(&lock, fewer.join("\n[[package]]\n")).unwrap();
        let lines = write_nodes(Registry::builtin(), &p, &hub, &[], &[], &cfg).unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("updated    boot/hub/Cargo.lock")),
            "{lines:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&lock).unwrap(),
            text,
            "no locked version moved"
        );
        f.verify_stamp().unwrap();
        std::fs::write(base.join("extensions/show/src/extra.rs"), "").unwrap();
        assert!(f.verify_stamp().is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A boot manifest gen cannot read or parse holds the developer's
    /// version: gen stops with the reason and leaves it, and the rest of
    /// the boot crate, as they are.
    fn a_boot_manifest_gen_cannot_take(name: &str, bytes: &[u8], why: &str) {
        let base = scratch(name);
        let seg = [node("seg", "stm32f401re", "nucleo-f401re", "node")];
        let none = Extensions::default();
        write(&base, &seg, &[], &[], &none).unwrap();
        let manifest = base.join("boot/seg/Cargo.toml");
        std::fs::write(&manifest, bytes).unwrap();
        let e = write(&base, &seg, &[], &[], &none).unwrap_err();
        assert!(e.contains("boot/seg/Cargo.toml") && e.contains(why), "{e}");
        assert_eq!(std::fs::read(&manifest).unwrap(), bytes);
        assert!(base.join("boot/seg/boot.rs").is_file());
        // Nor when the node's crate failed: nothing of it is pruned.
        let e = write(&base, &seg, &[], &["seg".into()], &none).unwrap_err();
        assert!(e.contains("boot/seg/Cargo.toml"), "{e}");
        assert_eq!(std::fs::read(&manifest).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_malformed_boot_manifest_stops_gen_and_is_kept() {
        a_boot_manifest_gen_cannot_take(
            "malformed",
            b"# Generated by `dagon gen`\n[package\nversion = \"0.2.0\"\n",
            "does not parse",
        );
    }

    #[test]
    fn an_unreadable_boot_manifest_stops_gen_and_is_kept() {
        a_boot_manifest_gen_cannot_take(
            "unreadable",
            b"# Generated by `dagon gen`\n\xff\xfe version = \"0.2.0\"\n",
            "cannot read",
        );
    }

    /// A node whose plan fails keeps its boot manifest (its version is the
    /// developer's); the rest of its generated files go.
    #[test]
    fn a_skipped_node_keeps_its_boot_manifest() {
        let base = scratch("skipkeep");
        let seg = [node("seg", "stm32f401re", "nucleo-f401re", "node")];
        let none = Extensions::default();
        write(&base, &seg, &[], &[], &none).unwrap();
        let manifest = base.join("boot/seg/Cargo.toml");
        let raised = std::fs::read_to_string(&manifest).unwrap().replacen(
            "version = \"0.1.0\"",
            "version = \"0.2.0\"",
            1,
        );
        std::fs::write(&manifest, &raised).unwrap();
        // An extension in no folder: the plan of seg fails.
        let bad = cfg(&base, &["missing"]);
        let lines = write(&base, &seg, &[], &[], &bad).unwrap();
        assert!(lines.iter().any(|l| l.starts_with("skipped")), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("kept       boot/seg/Cargo.toml")),
            "{lines:?}"
        );
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), raised);
        assert!(!base.join("boot/seg/boot.rs").exists());
        // The next gen that succeeds keeps the version.
        write(&base, &seg, &[], &[], &none).unwrap();
        assert!(std::fs::read_to_string(&manifest)
            .unwrap()
            .contains("version = \"0.2.0\""));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_kept_version_does_not_change_line_endings() {
        let base = scratch("crlf");
        let rel = "boot/seg/Cargo.toml";
        std::fs::create_dir_all(base.join("boot/seg")).unwrap();
        std::fs::write(base.join(rel), "[package]\r\nversion = \"0.2.0\"\r\n").unwrap();
        let rendered = "# Generated by `dagon gen`\r\n[package]\r\nname = \"seg-boot\"\r\n\
                        version = \"0.1.0\"\r\nedition = \"2021\"\r\n";
        let mine = developer_fields(&base, "seg").unwrap();
        let out = keep_developer_fields(rendered.to_string(), &mine).unwrap();
        assert_eq!(out, rendered.replace("0.1.0", "0.2.0"));
        let lf = rendered.replace("\r\n", "\n");
        let out = keep_developer_fields(lf.clone(), &mine).unwrap();
        assert_eq!(out, lf.replace("0.1.0", "0.2.0"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The boot crate's version is the developer's: gen keeps a raised
    /// one, brings the lock's own entry up to date and stamps the graph.
    #[test]
    fn a_raised_boot_crate_version_survives_gen() {
        use dagon_topology::defs::boot_folder::BootFolder;
        let base = scratch("raised");
        let hub = [node(
            "hub",
            "rp2040",
            "waveshare-rp2040-touch-lcd-1.28",
            "coordinator",
        )];
        let src = dagon_src();
        let p = ProjectRef {
            base: &base,
            config: "dagon.toml",
            src: &src,
            check_boot_graph: true,
            link_addr: &|_| None,
            recovery: &|_| Vec::new(),
        };
        let none = Extensions::default();
        write_nodes(Registry::builtin(), &p, &hub, &[], &[], &none).unwrap();
        let manifest = base.join("boot/hub/Cargo.toml");
        let text = std::fs::read_to_string(&manifest).unwrap();
        assert!(base.join("boot/hub/Cargo.lock").is_file());
        // The header names every field that is the developer's.
        let header: String = text.lines().take_while(|l| l.starts_with('#')).collect();
        for k in DEVELOPER_FIELDS {
            assert!(
                header.contains(&format!("`{k}` under [package]")),
                "{header}"
            );
        }
        let raised = text.replacen("version = \"0.1.0\"", "version = \"0.2.0\"", 1);
        assert_ne!(raised, text);
        std::fs::write(&manifest, &raised).unwrap();
        let lines = write_nodes(Registry::builtin(), &p, &hub, &[], &[], &none).unwrap();
        assert!(!lines.iter().any(|l| l.starts_with("skipped")), "{lines:?}");
        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), raised);
        assert_eq!(
            crate::srcver::crate_version(&base.join("boot/hub")).unwrap(),
            dagon_format::Version::new(0, 2, 0)
        );
        BootFolder::read(&base.join("boot/hub"))
            .unwrap()
            .verify_stamp()
            .unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn without_extensions_the_boot_crate_links_none() {
        let base = scratch("none");
        let seg = [node(
            "seg",
            "rp2040",
            "waveshare-rp2040-touch-lcd-1.28",
            "coordinator",
        )];
        write(&base, &seg, &[], &[], &cfg(&base, &[])).unwrap();
        let wiring = std::fs::read_to_string(base.join("nodes/seg/dagon/boot_wiring.rs")).unwrap();
        assert!(
            wiring.contains("pub type BootChain = dagon_events::Nop;"),
            "{wiring}"
        );
        let f =
            dagon_topology::defs::boot_folder::BootFolder::read(&base.join("boot/seg")).unwrap();
        assert!(f.meta.trusted.is_empty());
        f.check_hashes().unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gen_refuses_a_set_that_does_not_fit_by_name() {
        let base = scratch("refused");
        let seg = [node("seg", "stm32f401re", "nucleo-f401re", "node")];
        write(&base, &seg, &[], &[], &cfg(&base, &["show"])).unwrap();
        assert!(base.join("nodes/seg/dagon/boot_wiring.rs").is_file());
        // A refused set removes what the previous gen wrote for the node,
        // but the boot manifest whose version is the developer's.
        let lines = write(&base, &seg, &[], &[], &cfg(&base, &["nope"])).unwrap();
        assert_eq!(
            lines[0],
            "skipped    nodes/seg/dagon: extension nope is in no folder of [extensions] packages"
        );
        assert_eq!(
            lines[1],
            "kept       boot/seg/Cargo.toml (its version is yours)"
        );
        assert!(
            lines[2..].iter().all(|l| l.starts_with("removed")),
            "{lines:?}"
        );
        assert!(lines
            .iter()
            .any(|l| l.ends_with("nodes/seg/dagon/memory-boot-a.x")));
        assert!(!base.join("nodes/seg/dagon/boot_wiring.rs").exists());
        assert!(!base.join("boot/seg/boot.rs").exists());
        assert!(!base.join("nodes/seg/dagon/protection.toml").exists());
        // The boot core runs trusted extensions only.
        let lines = write(&base, &seg, &[], &[], &cfg(&base, &["logger"])).unwrap();
        assert!(
            lines[0].contains("boot extension logger is not trusted"),
            "{lines:?}"
        );
        // A trusted extension whose source changed after dagon.toml
        // declared its hash.
        let cfg = cfg(&base, &["show"]);
        std::fs::write(
            base.join("extensions/show/src/lib.rs"),
            "#![no_std]\n// more\n",
        )
        .unwrap();
        let lines = write(&base, &seg, &[], &[], &cfg).unwrap();
        assert!(
            lines[0].contains("trusted extension show") && lines[0].contains("hashes to"),
            "{lines:?}"
        );
        // A trusted manifest dagon.toml does not declare.
        let mut undeclared = cfg_with(&base, &["show"], &[]);
        undeclared.nodes.get_mut("seg").unwrap().trusted.clear();
        let lines = write(&base, &seg, &[], &[], &undeclared).unwrap();
        assert!(
            lines[0].contains("boot extension show is not trusted"),
            "{lines:?}"
        );
        // No DAGON boot stage: the reason is named.
        let watch = [node("seg", "esp32s3", "m5stopwatch", "node")];
        let lines = write(&base, &watch, &[], &[], &cfg_with(&base, &["show"], &[])).unwrap();
        assert!(
            lines[0].contains(
                "esp32s3 has no DAGON boot stage (its vendor's second stage starts the app)"
            ),
            "{lines:?}"
        );
        let e = write(&base, &[], &[], &[], &cfg_with(&base, &[], &[])).unwrap_err();
        assert!(e.contains("[extensions.nodes.seg]"), "{e}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `nodes/seg/dagon` made a link to `<base>/src` holding a user file;
    /// `make` returns false where the OS does not allow that link kind.
    fn through_a_link(name: &str, make: fn(&Path, &Path) -> bool) {
        let base = scratch(name);
        std::fs::create_dir_all(base.join("src")).unwrap();
        std::fs::write(base.join("src/user.rs"), "fn main() {}\n").unwrap();
        std::fs::create_dir_all(base.join("nodes/seg")).unwrap();
        if !make(&base.join("src"), &base.join("nodes/seg/dagon")) {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        let seg = [node("seg", "stm32f401re", "nucleo-f401re", "node")];
        let lines = write(&base, &seg, &[], &[], &cfg(&base, &["show"])).unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("nodes/seg/dagon is a link"), "{lines:?}");
        // dagon gen ends non-zero, naming the node and the reason.
        let e = crate::scaffold::outcome(&lines).unwrap_err();
        assert!(
            e.contains("nodes/seg/dagon") && e.contains("is a link"),
            "{e}"
        );
        // A node the crate step already reported skipped is not reported
        // again, and nothing goes through the link either.
        let again = write(&base, &seg, &[], &["seg".into()], &cfg(&base, &["show"])).unwrap();
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(std::fs::read_dir(base.join("src")).unwrap().count(), 1);
        assert!(base.join("src/user.rs").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gen_never_writes_or_removes_through_a_junction() {
        through_a_link("junction", |target, link| {
            if cfg!(windows) {
                let ok = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link.components().collect::<std::path::PathBuf>())
                    .arg(target.components().collect::<std::path::PathBuf>())
                    .output()
                    .unwrap()
                    .status
                    .success();
                assert!(ok, "mklink /J");
                true
            } else {
                false
            }
        });
    }

    #[test]
    fn gen_never_writes_or_removes_through_a_symlink() {
        through_a_link("symlink", |target, link| {
            #[cfg(unix)]
            return std::os::unix::fs::symlink(target, link).is_ok();
            // Windows allows directory symlinks only with the privilege.
            #[cfg(windows)]
            return std::os::windows::fs::symlink_dir(target, link).is_ok();
        });
    }

    #[test]
    fn gen_removes_only_files_it_wrote() {
        let base = scratch("unmarked");
        let seg = [node("seg", "stm32f401re", "nucleo-f401re", "node")];
        write(&base, &seg, &[], &[], &cfg(&base, &["show"])).unwrap();
        std::fs::write(base.join("nodes/seg/dagon/notes.md"), "mine\n").unwrap();
        let lines = write(&base, &seg, &[], &["seg".into()], &cfg(&base, &[])).unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("kept       nodes/seg/dagon/notes.md")),
            "{lines:?}"
        );
        assert!(base.join("nodes/seg/dagon/notes.md").is_file());
        assert!(!base.join("nodes/seg/dagon/boot_wiring.rs").exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
