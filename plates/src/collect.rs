//! Collection: turning a planned site into the files that serve it.
//!
//! The half of the work that needs a vault. Every document the plan admits is
//! read once, its body filtered for the gate's audience, its frontmatter
//! stripped of what must not travel and stamped with whatever the caller asks
//! for; every file those documents drag along — a referenced image, an
//! `attachments:` entry, a page's own stylesheet, the files a manifest covers —
//! is found, weighed, and named at the address it will be served from.
//!
//! No HTML is produced here. What comes out is [`CollectedSite`], and a
//! renderer, a publisher and a content diff all start from the same one — along
//! with the archive's spanning outline, which is the shape a renderer with no
//! workspace cannot ask for itself. See [`CollectOptions::spanning_root`].
//!
//! # The anchor
//!
//! The rule this module exists for. A site's front page's *directory* becomes
//! the site's root, and every published coordinate — a source key, a page's
//! destination, an attachment — is written relative to it. See [`anchor_of`].
//!
//! It is also the one place two correct answers disagree: a leading `/` means
//! the *vault* root to [`prov::link::resolve`] and the *site* root to
//! `plates_render`. `push_canonical_ref` is where they are reconciled, and a
//! vault-rooted site anchors at `""`, where the whole question is a no-op.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use prov::link::BodyLink;
use prov::prov_graph::manifest::{MANIFEST_KEY, Manifest};
use prov::{IdIndex, Storage, Workspace};

use plates_render::visibility::{Audience, filter_body};

use crate::digest::{self, DigestMemo, Elsewhere};
use crate::error::{Error, Result};
use crate::source::{Attachment, CollectedSite, SourceFile};
use crate::spec::{IndexDirectory, SitePlan};

/// What a caller wants stamped into a collected document's frontmatter, beyond
/// the keys [`CollectOptions::strip_keys`] removes.
///
/// The hook exists because the two callers disagree, and both are right. A
/// local build wants the document as the vault wrote it. A publish wants its
/// durable public identity written in, because the id lives in the registry
/// rather than the body — so without a stamp the uploaded bytes of a
/// (re)published document are identical to the last ones, the content diff
/// calls it unchanged, and nothing re-registers it.
///
/// The document on disk is never touched either way. This shapes the *collected
/// copy* only.
pub trait SourceStamp {
    /// Add to `fm` for the document at `path`, whose identity is `id`.
    fn stamp(&self, path: &Path, id: Option<&str>, fm: &mut prov::meta::Mapping);
}

/// A stamp that adds nothing — the collected frontmatter is the document's own,
/// less whatever was stripped.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoStamp;

impl SourceStamp for NoStamp {
    fn stamp(&self, _path: &Path, _id: Option<&str>, _fm: &mut prov::meta::Mapping) {}
}

/// Where an id-form body link lands, in site coordinates.
///
/// The render layer resolves links by *path*: it holds the collected sources
/// under their site-relative names and rewrites a `.md` href to the page that
/// source became. An `id:` reference is not a path in any coordinate system it
/// can see, so it used to reach the render untouched and ship as a dead
/// `href="id:…"`. Collection answers the question instead, because collection
/// is the layer holding a registry — and, under a [mount](crate::mount), the
/// registries of every peer whose pages share the site.
///
/// `workspace` is the qualifier of a foreign reference (`id:notes/ajp7eq`) and
/// `None` for a local one. The answer is a **site-root-absolute source path**,
/// `/notes/post.md`: the coordinates [`SourceFile::source_rel_path`] is written
/// in, with the leading slash the render reads as the site's root. A link the
/// resolver cannot answer is left exactly as written.
pub trait IdLinks {
    /// The site-root-absolute source path `id` names, or `None`.
    fn resolve(&self, workspace: Option<&str>, id: &str) -> Option<String>;
}

/// An answer to nothing — every id-form link is left as written, which is what
/// every site collected before the question was asked got.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoIdLinks;

impl IdLinks for NoIdLinks {
    fn resolve(&self, _workspace: Option<&str>, _id: &str) -> Option<String> {
        None
    }
}

/// Resolve id-form links against one registry, in one site's coordinates.
///
/// The ordinary single-workspace answer, and the building block a mount
/// composes: local `id:<id>` references, and references qualified with this
/// workspace's own name, resolve through `id_by_path` inverted and rebased onto
/// the anchor; a reference qualified with any other name is [`foreign`]'s to
/// answer, and `None` when there is no such table.
///
/// [`foreign`]: Self::foreign
#[derive(Debug, Clone)]
pub struct RegistryLinks<'a> {
    /// What this workspace calls itself — empty when it is anonymous, in which
    /// case no qualified reference is local.
    pub workspace_id: &'a str,
    /// Site-root-absolute source path by id, for this workspace's documents.
    pub local: HashMap<String, String>,
    /// The same, for every *other* workspace whose pages share this site, keyed
    /// by `(workspace name, id)`. Empty for a site with no mounts.
    pub foreign: &'a HashMap<(String, String), String>,
}

impl<'a> RegistryLinks<'a> {
    /// The local half, from a registry's `path → id` map and the site's anchor.
    ///
    /// `mount` is the site-relative directory this workspace's pages land in —
    /// `""` for the site itself, `"notes/"` for a mounted peer — so a page
    /// resolving its own sibling by id lands on the sibling's mounted address.
    pub fn new(
        workspace_id: &'a str,
        id_by_path: &HashMap<PathBuf, String>,
        anchor: &Path,
        mount: &str,
        foreign: &'a HashMap<(String, String), String>,
    ) -> Self {
        let local = id_by_path
            .iter()
            .map(|(path, id)| {
                (
                    id.clone(),
                    format!("/{mount}{}", collected_source_path(path, anchor)),
                )
            })
            .collect();
        Self {
            workspace_id,
            local,
            foreign,
        }
    }
}

impl IdLinks for RegistryLinks<'_> {
    fn resolve(&self, workspace: Option<&str>, id: &str) -> Option<String> {
        match workspace {
            None => self.local.get(id).cloned(),
            // A reference qualified with the reading workspace's own name is
            // local — prov's self-qualification rule, applied here so the two
            // spellings of one document land on one page.
            Some(name) if !self.workspace_id.is_empty() && name == self.workspace_id => {
                self.local.get(id).cloned()
            }
            Some(name) => self
                .foreign
                .get(&(name.to_string(), id.to_string()))
                .cloned(),
        }
    }
}

/// Everything a collection needs that the plan does not carry.
pub struct CollectOptions<'a> {
    /// The audience whose `:vis[...]` regions survive in each collected body.
    ///
    /// The plan already decided *which documents* leave; this decides which
    /// parts of each one does. Both halves read the same name, and they have to:
    /// a body filtered for one audience inside a site gated for another is a
    /// disclosure with no one to notice it.
    pub audience: &'a str,
    /// The audiences [`audience`](Self::audience) also reads — the rest of
    /// its reach, as [`SitePlan::reach`](crate::SitePlan::reach) carries it —
    /// whose `:vis[...]` regions survive too. A region for `friends` is the
    /// family's to read when the family reads friends, as the friends page
    /// itself is.
    ///
    /// Empty reads nothing beyond `audience`. It can only widen which regions
    /// survive; it never decides which documents leave, which the plan did.
    pub reach: &'a [String],
    /// The document field the gate reads [`audience`](Self::audience) out of
    /// — [`SiteSpec::gate_field`](crate::SiteSpec::gate_field), or
    /// [`AUDIENCE_FIELD`](crate::AUDIENCE_FIELD).
    ///
    /// What lets a *referenced* file be withheld on the same terms a linked
    /// page is. A page's body may embed a payload whose sidecar the plan did
    /// not admit; when that sidecar declares who the file is for under this
    /// field, the site is not among them and the bytes stay home. A sidecar
    /// that declares nothing is carried by the page that embeds it, as every
    /// attachment written before sidecars could say who they were for is.
    pub gate_field: &'a str,
    /// Top-level frontmatter keys removed from the collected source.
    ///
    /// A collected document is routinely served publicly, so internal
    /// configuration must not ride along in it. Author-facing metadata — title,
    /// description, dates — is not this list's business.
    pub strip_keys: &'a [&'a str],
    /// What else goes into the collected frontmatter. See [`SourceStamp`].
    pub stamp: &'a dyn SourceStamp,
    /// Each document's identity by path — prov's registry ids, built once by
    /// the caller and shared across every site in a run.
    ///
    /// A document not in the map falls back to its own frontmatter `id`, which
    /// is where the authoritative one lives under `id_storage: both`/
    /// `frontmatter`, or when an imported vault's registry is stale.
    pub id_by_path: &'a HashMap<PathBuf, String>,
    /// The archive's links, inverted: every document to the documents that link
    /// to it, workspace-relative. [`prov::Workspace::backlinks`] is where one
    /// comes from.
    ///
    /// The caller's for the reason [`id_by_path`](Self::id_by_path) is: taking
    /// it means a census of every document in the archive, and a run that
    /// publishes four sites should pay for that once rather than four times.
    /// It is the *vault's* map, deliberately — narrowing it to what a site may
    /// name is this module's job, because only the plan knows which set that
    /// is, and doing it here is what keeps a withheld document out of
    /// [`SourceFile::inbound`].
    ///
    /// An empty map is a legitimate answer, and means no page learns who links
    /// to it.
    pub backlinks: &'a BTreeMap<PathBuf, Vec<prov::Backlink>>,
    /// The archive's links *uninverted* — [`prov::Workspace::census`]'s, and the
    /// same one [`crate::plan_site`] is given, for the same reason: one walk per
    /// run rather than one per site.
    ///
    /// [`backlinks`](Self::backlinks) answers "who links here"; this answers
    /// "what does this document link to", which no inversion can give back —
    /// and which is what puts a page's own typed relations
    /// ([`SourceFile::outbound`]) in reach of a template.
    ///
    /// Only the frontmatter half is read. A link written in prose has no
    /// relation to be filed under and already reaches a reader through the
    /// inbound map, so it is passed over here rather than gathered under an
    /// invented name.
    ///
    /// `&[]` is a legitimate answer, and means no page learns what it links to.
    pub census: &'a [prov::CensusEntry],
    /// The document the site's **spanning outline** is walked from — the vault's
    /// root document, the same one the plan was walked from.
    ///
    /// Naming it is what lets the collected site carry
    /// [`CollectedSite::outline`], and therefore what lets the render layer build
    /// a nav from the relation this workspace *configures* rather than from one
    /// dialect's `contents:`/`part_of:` spelling. `None` collects no outline,
    /// and the nav falls back to those strings — which is what every site
    /// published before this got, and correct for the vaults that spell their
    /// spine that way.
    ///
    /// It costs one more walk of the reachable set. Inside a read scope that is
    /// a walk of prov's memo rather than of the disk.
    pub spanning_root: Option<&'a Path>,
    /// What each attachment hashed to last time, and what is known of one
    /// whose bytes are not on this disk. See [`crate::digest`].
    pub digests: &'a dyn DigestMemo,
    /// How an attachment's bytes are digested when the memo does not recognize
    /// it.
    ///
    /// The caller's, not this crate's: the digest is a *protocol* — it is
    /// compared against what some other system reports — so the algorithm
    /// belongs to whoever will do the comparing. A caller that never reads
    /// [`Attachment::hash`] can pass anything.
    pub digest: fn(&[u8]) -> String,
    /// Where each id-form body link lands. See [`IdLinks`].
    ///
    /// [`NoIdLinks`] leaves every `id:` reference as written; [`RegistryLinks`]
    /// is the ordinary answer for a workspace with a registry, and what a
    /// [mount](crate::mount) composes across peers.
    pub id_links: &'a dyn IdLinks,
    /// The directory below the site root this collection lands in, with its
    /// trailing slash — `""` for the site itself, `"notes/"` for a peer
    /// [mounted](crate::mount) under its name.
    ///
    /// Every published coordinate is prefixed with it: source paths,
    /// destinations, attachment keys, inbound and outbound edges. Two things
    /// are not. A `serve_at:` claim is written from the site root already and
    /// means the site's root, not the mount's; and the front page of a mounted
    /// collection is not the *site's* front page, so it lands at
    /// `<mount>index.html` with [`SourceFile::is_index`] false.
    pub mount: &'a str,
}

/// Collect one planned site's sources + attachments.
///
/// The plan is the caller's — [`crate::plan_site`] makes one, and a caller that
/// selects documents some other way can hand `collect_documents` its own list
/// instead. What this adds on top of the plan is the anchor, the front page's
/// two shapes, and the walk.
///
/// When the site declares no `index:`, **no source is flagged as the index**,
/// and the render layer synthesizes a front page from the entries. The
/// alternative — promoting whichever document sorted first — is what made a
/// site's front page, and through [`SourceFile::is_index`] its published
/// identity, depend on traversal order.
pub async fn collect_site<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    plan: &SitePlan,
    opts: &CollectOptions<'_>,
) -> Result<CollectedSite> {
    let mut docs: Vec<(PathBuf, bool)> = plan
        .entries
        .iter()
        .map(|doc| {
            let is_index = plan.index.as_deref() == Some(doc.path.as_path());
            (doc.path.clone(), is_index)
        })
        .collect();

    // Where the site's own root is, on disk — see [`anchor_of`].
    let anchor = anchor_of(plan);

    // A front page that is a *directory* is not collected as a document at all.
    // A manifest node has no body — it is a claim over a set of files — so
    // rendering it would publish an empty page at the site's own root, and the
    // authored `index.html` sitting inside the directory it covers would never
    // be uploaded. The directory ships as bytes instead, below.
    match plan.index_directory.as_ref() {
        Some(dir) => {
            // Belt and braces: the node is the site's frame either way, and a
            // vault that also has it in the gate's set (an export with no view
            // narrowing it) would otherwise render it as an ordinary entry.
            if let Some(index) = plan.index.as_deref() {
                docs.retain(|(path, _)| path != index);
            }
            let mut collected =
                collect_documents_owning(ws, &docs, &anchor, opts, plan.own_page.as_deref())
                    .await?;
            collected.attachments =
                cover(ws, opts, dir, std::mem::take(&mut collected.attachments)).await;
            collected.verbatim_front_page = true;
            Ok(collected)
        }
        None => {
            // The front page is the site's *frame*, not one of its entries, so
            // it is usually not in the set above: a site's index is typically
            // its view's anchor, and prov scopes a view to the subtree below the
            // anchor. Ship it anyway — a site whose front page was never
            // uploaded serves a 404 at its own root.
            //
            // `site_plan` has already confirmed the gate admits it, which is the
            // check that matters; appending here cannot widen what leaves.
            if let Some(index) = plan.index.as_deref()
                && !docs.iter().any(|(path, _)| path == index)
            {
                docs.push((index.to_path_buf(), true));
            }
            collect_documents_owning(ws, &docs, &anchor, opts, plan.own_page.as_deref()).await
        }
    }
}

/// A site's **anchor**: the directory its front page sits in, and therefore the
/// directory every published path is written relative to.
///
/// A vault whose index is its root document anchors at `""`, which rebases
/// nothing — which is the ordinary case, and why anchoring changes no such
/// site's URLs. A site fronted by `www/index.html` anchors at `www`,
/// and its sibling documents publish at `/about/index.html` rather than
/// `/www/about/index.html`: the front page's own links were written from inside
/// that directory, so serving it anywhere else breaks every one of them.
///
/// A site fronted by a covered directory anchors at the directory itself, which
/// is the rebasing `cover` was already doing for the files the manifest
/// claims. Naming it once here is what makes the documents and the assets agree.
pub fn anchor_of(plan: &SitePlan) -> PathBuf {
    // An audience's own page fronts the site from wherever the vocabulary
    // keeps it (`vocab/family.md`), and it links out the way any document
    // does, from there. The site is the archive's, so it is anchored at the
    // archive's root: anchoring at `vocab/` would publish nothing differently
    // except the one directory nobody reads.
    if plan.own_page.is_some() && plan.own_page == plan.index {
        return PathBuf::new();
    }
    match plan.index_directory.as_ref() {
        Some(dir) => dir.root.clone(),
        None => plan
            .index
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_default(),
    }
}

/// Strip the site's anchor from a workspace-relative path.
///
/// A path outside the anchor is left alone rather than forced under it: it has
/// no site-relative name to be given, and inventing one (`../notes/x.html`)
/// would be a path no object store can hold. It publishes where it always did.
pub fn rebase(path: &Path, anchor: &Path) -> PathBuf {
    if anchor.as_os_str().is_empty() {
        return path.to_path_buf();
    }
    path.strip_prefix(anchor)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| path.to_path_buf())
}

/// The attachments a site fronted by a covered directory ships: the directory's
/// front page, every file its manifest covers, and then whatever the site's
/// remaining pages referenced.
///
/// **The directory is rebased onto the site root.** A row reading `logo.png`
/// under `root: www/` is published at `logo.png`, not `www/logo.png`, because
/// the authored `index.html` being served at the site root asked for it by that
/// name. Rebasing is the whole reason a manifest node makes a usable front page:
/// the directory was written to be served as a site, and it becomes one without
/// a single link inside it being rewritten.
///
/// `referenced` — the ordinary body/frontmatter attachments — is appended after,
/// and a key the directory already claims wins. Losing an authored asset to a
/// collision would break the page a reader lands on; losing a referenced one
/// breaks an image somewhere further in.
async fn cover<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    opts: &CollectOptions<'_>,
    dir: &IndexDirectory,
    referenced: Vec<Attachment>,
) -> Vec<Attachment> {
    let mut out: Vec<Attachment> = Vec::with_capacity(dir.files.len() + referenced.len() + 1);
    let mut claimed: HashSet<String> = HashSet::new();

    // The front page first, so it is the one thing a truncated or failed
    // collection is least likely to be missing.
    for rel in std::iter::once(&dir.front_page).chain(dir.files.iter()) {
        let dest_rel = rel.to_string_lossy().replace('\\', "/");
        if !claimed.insert(dest_rel.clone()) {
            continue;
        }
        // Best-effort, exactly as a referenced attachment is: a row whose file
        // has vanished is drift for `prov manifest` to report, and refusing to
        // publish the site over it would take the whole front page down for one
        // missing photograph.
        if let Some(att) = weigh(ws, opts, dest_rel, dir.root.join(rel)).await {
            out.push(att);
        }
    }

    for att in referenced {
        if claimed.insert(att.dest_rel.clone()) {
            out.push(att);
        }
    }
    out
}

/// A manifest node's `manifest:` as its collected copy carries it: not the path
/// of the document holding the rows, which the renderer could not read, but the
/// rows themselves.
///
/// The shape is the manifest document's own — `root` and `files`, each row its
/// `path` and whatever else it says about its file — so a template reading it
/// reads what `prov` wrote. Two things change on the way:
///
/// - **`root` is written from the site's root** (`/photos/`), in the coordinates
///   [`weigh_attachment`] ships each file at. The manifest wrote it relative to
///   itself, and the node, the manifest and the covered directory need not
///   share a directory.
/// - **The digests stay home.** A row's `hash` is a fixity baseline for the
///   vault; the page has no use for it, and on an archive of ten thousand
///   photographs it is most of the bytes.
fn inline_manifest(
    manifest_doc: &Path,
    mut manifest: Manifest,
    anchor: &Path,
    mount: &str,
) -> prov::meta::Value {
    manifest.root = collected_root(manifest_doc, &manifest, anchor, mount);
    for row in &mut manifest.files {
        row.hash = None;
    }
    // `to_mapping` writes the document, title first; the rows have no title.
    let mut mapping = manifest.to_mapping("");
    mapping.shift_remove("title");
    prov::meta::Value::Mapping(mapping)
}

/// A manifest's covered root as its collected copy writes it: from the site's
/// root, mount included (`/photos/`).
fn collected_root(manifest_doc: &Path, manifest: &Manifest, anchor: &Path, mount: &str) -> String {
    let root = rebase(&manifest.covered_root(manifest_doc), anchor)
        .to_string_lossy()
        .replace('\\', "/");
    if root.is_empty() {
        format!("/{mount}")
    } else {
        format!("/{mount}{root}/")
    }
}

/// The extension a held manifest's rows ship under, in place of its page's
/// `.html`: `photo.html` → `photo.rows.json`.
const ROWS_EXTENSION: &str = "rows.json";

/// How many of a held manifest's rows its page shows: the last by path, which
/// in a folder-per-day archive are the newest.
const HELD_SAMPLE: usize = 8;

/// Where a held manifest's rows ship, given where its page does: beside it,
/// under the page's own stem.
fn rows_dest(page_dest: &str) -> String {
    Path::new(page_dest)
        .with_extension(ROWS_EXTENSION)
        .to_string_lossy()
        .replace('\\', "/")
}

/// A *held* manifest node's `manifest:` as its collected copy carries it, and
/// the bytes of the rows attachment published at `rows_dest`.
///
/// The keeper's address (`held.at`) stays home: no reader of a published site
/// can use it, and it names the keeper's network. What is left says who keeps
/// the files, how many there are, where the rows are, and a sample to show:
///
/// ```yaml
/// manifest:
///   root: /photo/
///   held: {by: Harris NAS}
///   count: 80857
///   rows: /photo.rows.json
///   sample:
///     - {path: 2026-10-27/IMG_0412.HEIC, sha256: 9f86…}
/// ```
///
/// `rows` is written from the site's root, as `root` is. The rows themselves
/// are [`held_rows`].
fn inline_held(
    manifest_doc: &Path,
    manifest: &Manifest,
    anchor: &Path,
    mount: &str,
    rows_dest: &str,
) -> (prov::meta::Value, Vec<u8>) {
    let sample = held_sample(&manifest.files);
    inline_held_showing(manifest_doc, manifest, anchor, mount, rows_dest, sample)
}

/// [`inline_held`], showing `sample` rather than the rows last by path.
fn inline_held_showing(
    manifest_doc: &Path,
    manifest: &Manifest,
    anchor: &Path,
    mount: &str,
    rows_dest: &str,
    sample: Vec<(&prov::prov_graph::manifest::ManifestEntry, &str)>,
) -> (prov::meta::Value, Vec<u8>) {
    use prov::meta::{Mapping, Value};

    let by = manifest.held.as_ref().map_or("", |held| held.by.as_str());
    let (bytes, count) = held_rows(by, &manifest.files);

    let mut held = Mapping::new();
    held.insert("by".into(), Value::String(by.to_string()));
    let sample = sample
        .into_iter()
        .map(|(row, hex)| {
            let mut entry = Mapping::new();
            entry.insert(
                "path".into(),
                Value::String(prov::prov_graph::manifest::slash_path(&row.path)),
            );
            entry.insert("sha256".into(), Value::String(hex.to_ascii_lowercase()));
            Value::Mapping(entry)
        })
        .collect();

    let mut mapping = Mapping::new();
    mapping.insert(
        "root".into(),
        Value::String(collected_root(manifest_doc, manifest, anchor, mount)),
    );
    mapping.insert("held".into(), Value::Mapping(held));
    mapping.insert("count".into(), Value::Int(count as i64));
    mapping.insert("rows".into(), Value::String(format!("/{rows_dest}")));
    mapping.insert("sample".into(), Value::Sequence(sample));
    (Value::Mapping(mapping), bytes)
}

/// An album's collected `manifest:`, and what it ships.
///
/// The album stands for the rows it picks, in its own order, as though they
/// were a manifest of their own:
///
/// - **From a held archive**, it is a held collection of its picks: the rows
///   attachment beside its page lists only them, and its sample is its first
///   picks, which are the ones its author put first. A reader asks the
///   archive's keeper for each, by the hash it already uses; a keeper
///   serving a circle answers only what an album given to that circle picks.
/// - **From an archive that is here**, the picked files ship at their own
///   paths, as a manifest's do, and the page lists them.
///
/// Neither names the archive: its node is not on the site, and its rows that
/// were not picked never leave.
#[allow(clippy::too_many_arguments)]
async fn inline_album<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    opts: &CollectOptions<'_>,
    path: &Path,
    dest_path: &str,
    view: prov::album::AlbumView,
    anchor: &Path,
    seen_attachments: &mut HashSet<String>,
    attachments: &mut Vec<Attachment>,
) -> prov::meta::Value {
    let prov::album::AlbumView { source, picked, .. } = view;
    let mut manifest = source.manifest;
    manifest.files = picked.into_iter().map(|(_, row)| row).collect();
    if manifest.held.is_some() {
        let rows_dest = rows_dest(dest_path);
        let sample = manifest
            .files
            .iter()
            .filter_map(|row| Some((row, row_sha256(row)?)))
            .take(HELD_SAMPLE)
            .collect();
        let (inlined, bytes) = inline_held_showing(
            &source.manifest_doc,
            &manifest,
            anchor,
            opts.mount,
            &rows_dest,
            sample,
        );
        let rows_source = path.with_extension(ROWS_EXTENSION);
        if seen_attachments.insert(rows_source.to_string_lossy().into_owned()) {
            attachments.push(Attachment {
                dest_rel: rows_dest,
                source_path: rows_source,
                hash: (opts.digest)(&bytes),
                len: bytes.len() as u64,
                bytes: Some(bytes),
                mime_type: "application/json".into(),
            });
        }
        return inlined;
    }
    for row in &manifest.files {
        let canonical = manifest
            .file_path(&source.manifest_doc, row)
            .to_string_lossy()
            .into_owned();
        if !seen_attachments.insert(canonical.clone()) {
            continue;
        }
        if let Some(attachment) = weigh_attachment(ws, opts, &canonical, anchor).await {
            attachments.push(attachment);
        }
    }
    inline_manifest(&source.manifest_doc, manifest, anchor, opts.mount)
}

/// A row's SHA-256 as bare hex, or `None` for a row with no hash or another
/// kind of one, which the rows leave out: a reader names a file to its keeper
/// by this, and could not by anything else.
fn row_sha256(row: &prov::prov_graph::manifest::ManifestEntry) -> Option<&str> {
    let hex = row.hash.as_deref()?.strip_prefix("sha256:")?;
    (!hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

/// A held manifest's rows as the attachment carries them, and how many:
///
/// ```json
/// {"v":1,"by":"Harris NAS","count":2,"files":[["2019/a.jpg","9f86…"],["2019/b.jpg","e3b0…"]]}
/// ```
///
/// In the manifest's order, each its path below the manifest's root and its
/// SHA-256 as lowercase hex. A row without one is left out, and `count` counts
/// what is written.
///
/// Written straight into one string sized up front, because the manifest this
/// is for has eighty thousand rows and is read on a NAS with 2 GB: one pass to
/// count, one to write, and nothing allocated per row.
fn held_rows(by: &str, rows: &[prov::prov_graph::manifest::ManifestEntry]) -> (Vec<u8>, usize) {
    let count = rows.iter().filter(|row| row_sha256(row).is_some()).count();
    // A path and a digest, quoted, with their punctuation: generous for a
    // photo archive's `2019-07-04/IMG_1234.HEIC`.
    let mut json = String::with_capacity(64 + by.len() + count * 112);
    json.push_str(r#"{"v":1,"by":"#);
    push_json_str(&mut json, by);
    json.push_str(r#","count":"#);
    json.push_str(&count.to_string());
    json.push_str(r#","files":["#);
    let mut first = true;
    for row in rows {
        let Some(hex) = row_sha256(row) else {
            continue;
        };
        if !first {
            json.push(',');
        }
        first = false;
        json.push('[');
        push_json_path(&mut json, &row.path);
        json.push_str(",\"");
        json.extend(hex.chars().map(|c| c.to_ascii_lowercase()));
        json.push_str("\"]");
    }
    json.push_str("]}");
    (json.into_bytes(), count)
}

/// The [`HELD_SAMPLE`] rows with a SHA-256 that sort last by path, last first,
/// each with its hex: what a held manifest's page shows of it. Kept as a short
/// sorted list while the rows go by, rather than by sorting all of them.
fn held_sample(
    rows: &[prov::prov_graph::manifest::ManifestEntry],
) -> Vec<(&prov::prov_graph::manifest::ManifestEntry, &str)> {
    let mut sample: Vec<(&prov::prov_graph::manifest::ManifestEntry, &str)> =
        Vec::with_capacity(HELD_SAMPLE + 1);
    for row in rows {
        let Some(hex) = row_sha256(row) else {
            continue;
        };
        if sample.len() == HELD_SAMPLE
            && slash_bytes(&row.path).cmp(slash_bytes(&sample[HELD_SAMPLE - 1].0.path))
                != std::cmp::Ordering::Greater
        {
            continue;
        }
        let at = sample
            .iter()
            .position(|(kept, _)| slash_bytes(&row.path).gt(slash_bytes(&kept.path)))
            .unwrap_or(sample.len());
        sample.insert(at, (row, hex));
        sample.truncate(HELD_SAMPLE);
    }
    sample
}

/// A row's path `/`-joined, as [`slash_path`](prov::prov_graph::manifest::slash_path)
/// writes it, without building the string: the bytes for comparing, and the
/// characters for writing.
fn slash_bytes(path: &Path) -> impl Iterator<Item = u8> + '_ {
    path.components().enumerate().flat_map(|(i, c)| {
        (i > 0)
            .then_some(b'/')
            .into_iter()
            .chain(c.as_os_str().as_encoded_bytes().iter().copied())
    })
}

/// Write `path`, `/`-joined, into `out` as a JSON string.
fn push_json_path(out: &mut String, path: &Path) {
    out.push('"');
    for (i, part) in path.components().enumerate() {
        if i > 0 {
            out.push('/');
        }
        push_json_escaped(out, &part.as_os_str().to_string_lossy());
    }
    out.push('"');
}

/// Write `text` into `out` as a JSON string.
fn push_json_str(out: &mut String, text: &str) {
    out.push('"');
    push_json_escaped(out, text);
    out.push('"');
}

/// `text`, escaped for the inside of a JSON string.
fn push_json_escaped(out: &mut String, text: &str) {
    use std::fmt::Write as _;
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

/// Collect an explicit list of documents: read each one, filter its body for
/// the gate's audience, strip the keys that must not travel, stamp whatever the
/// caller asks for, and gather the files they reference.
///
/// The collection body [`collect_site`] runs, exposed because a caller that
/// chooses its documents some other way — a whole-audience walk, a hand-picked
/// set — wants the same treatment of them and must not grow a second copy of
/// it.
///
/// `docs` pairs each document's workspace-relative path with whether it is the
/// site's index page. At most one entry should be flagged; none is legitimate
/// and means the renderer synthesizes a front page.
///
/// `anchor` is the site's [anchor directory](anchor_of): every published path —
/// a source key, a dest page, an attachment — is written relative to it. The
/// *source* paths are rebased too, deliberately: the server hands
/// `plates_render` the object key with the site prefix removed, so a nav link,
/// a `transform_links` in-set test and an emitted href only agree with each
/// other if all three see the same coordinates.
pub async fn collect_documents<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    docs: &[(PathBuf, bool)],
    anchor: &Path,
    opts: &CollectOptions<'_>,
) -> Result<CollectedSite> {
    collect_documents_owning(ws, docs, anchor, opts, None).await
}

/// The settings an audience's own page carries *for* its site, which are the
/// author's and not the reader's: which page fronts the site, and the theme's
/// paths. Stripped from that page's published copy.
const OWN_PAGE_SETTINGS: &[&str] = &[crate::term::FRONT_PAGE_KEY, crate::term::TERM_SITE_KEY];

/// [`collect_documents`], told which document is the audience's own page —
/// [`SitePlan::own_page`] — so its site settings stay home.
async fn collect_documents_owning<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    docs: &[(PathBuf, bool)],
    anchor: &Path,
    opts: &CollectOptions<'_>,
    own_page: Option<&Path>,
) -> Result<CollectedSite> {
    let mut sources = Vec::with_capacity(docs.len());
    let mut attachments = Vec::new();
    let mut withheld = Vec::new();
    let mut seen_attachments: HashSet<String> = HashSet::new();
    // Which document claimed each published destination, so a second claim on
    // one destination is refused rather than silently overwritten — see
    // [`claim_dest`].
    let mut claimed: HashMap<String, PathBuf> = HashMap::new();
    // What this site publishes as *pages*, so an explicitly listed attachment
    // that is also one of them is not shipped a second time as opaque bytes.
    let page_paths: HashSet<&Path> = docs.iter().map(|(path, _)| path.as_path()).collect();
    // What each document links out to, gathered once for the whole site rather
    // than by re-scanning the archive's census per page — see
    // [`site_relations`].
    let mut relations = site_relations(opts.census, &page_paths, anchor, opts.mount);
    // The registry read backwards, for the `id:` references to a card that
    // [`retarget_cards`] has to find on disk.
    let path_by_id: HashMap<&str, &Path> = opts
        .id_by_path
        .iter()
        .map(|(path, id)| (id.as_str(), path.as_path()))
        .collect();

    let readers: Vec<&str> = std::iter::once(opts.audience)
        .chain(opts.reach.iter().map(String::as_str))
        .collect();

    // A stretch at a time, so the parsing is spread over every core while the
    // bodies held at once stay bounded.
    for stretch in docs.chunks(STRETCH) {
        let gathered = gather(
            ws,
            stretch,
            anchor,
            opts,
            &readers,
            &page_paths,
            &path_by_id,
        )
        .await;
        for ((path, is_root), gathered) in stretch.iter().zip(gathered) {
            let is_root = *is_root;
            let (parsed, prose) = gathered?;

            // An attachment sidecar is a node like any other — it has a title, a
            // place in the tree, an audience of its own — and it publishes as one:
            // a page the renderer fills with the payload (`plates_render::
            // attachment`), listed by its parent, walked by the pager, and the
            // payload itself shipped beside it as an attachment at the sibling
            // path the sidecar declares. A sidecar reaches a plan by declaring the
            // audience itself, or under a `*` audience; before this it was skipped
            // outright, and its payload reached a site only by way of a body
            // reference in some other page.
            if parsed.is_attachment()
                && let Some(content) = parsed.content_attr()
            {
                let mut refs = Vec::new();
                push_canonical_ref(path, content, true, anchor, &page_paths, &mut refs);
                for canonical in refs {
                    if !seen_attachments.insert(canonical.clone()) {
                        continue;
                    }
                    if let Some(attachment) = weigh_attachment(ws, opts, &canonical, anchor).await {
                        attachments.push(attachment);
                    }
                }
            }

            let rebased = rebase(path, anchor);
            // The same destination rule `plates_render` renders by — the same
            // *function*, so the two cannot drift — applied here because a caller
            // needs the address before there is a render to read it off. That rule
            // is the extension swap, plus a folder note (`page/page.md`) landing on
            // its directory's `index.html`; `plates_render::output_filename` holds
            // both and says why. A `serve_at:` claim is **not** rebased onto the
            // site's anchor: it is written from the site's root already, which is
            // the coordinate rebasing produces.
            let dest_path = if is_root {
                format!("{}index.html", opts.mount)
            } else {
                declared_dest(&parsed.meta).unwrap_or_else(|| {
                    format!(
                        "{}{}",
                        opts.mount,
                        plates_render::output_filename(&rebased.to_string_lossy())
                    )
                })
            };

            // A manifest node is the bulk form of a sidecar, and publishes on the
            // same terms: a page the renderer fills with a listing of the covered
            // files (`plates_render::manifest`), and every file the manifest names
            // shipped at its own path. The rows travel in the collected copy —
            // see [`inline_manifest`] — because the renderer reads no files.
            //
            // A front page that is a manifest node never reaches here; it is the
            // site's covered directory, shipped by [`cover`].
            let inlined = match parsed.manifest_attr() {
                Some(_) => ws.manifest_of(path).await.map_err(|e| Error::Document {
                    path: path.clone(),
                    reason: e.to_string(),
                })?,
                None => None,
            };
            let inlined = match inlined {
                // A held manifest's files are kept on another machine (prov's
                // `held`): an archive too big to carry, which a reader asks its
                // keeper for. None ships, and the copy lists none, so the page is
                // not eighty thousand links to nothing.
                //
                // Its rows do travel, as one generated attachment beside the page
                // (`<stem>.rows.json`), which a publisher seals with the rest of
                // the site: a member's browser names a photograph to the keeper by
                // them. See [`held_rows`].
                Some((manifest_doc, manifest)) if manifest.held.is_some() => {
                    let rows_dest = rows_dest(&dest_path);
                    let (inlined, bytes) =
                        inline_held(&manifest_doc, &manifest, anchor, opts.mount, &rows_dest);
                    let source = path.with_extension(ROWS_EXTENSION);
                    if seen_attachments.insert(source.to_string_lossy().into_owned()) {
                        attachments.push(Attachment {
                            dest_rel: rows_dest,
                            source_path: source,
                            hash: (opts.digest)(&bytes),
                            len: bytes.len() as u64,
                            bytes: Some(bytes),
                            mime_type: "application/json".into(),
                        });
                    }
                    Some(inlined)
                }
                Some((manifest_doc, manifest)) => {
                    for row in &manifest.files {
                        let canonical = manifest
                            .file_path(&manifest_doc, row)
                            .to_string_lossy()
                            .into_owned();
                        if !seen_attachments.insert(canonical.clone()) {
                            continue;
                        }
                        // Best-effort, as every attachment is: a row whose file has
                        // vanished is drift for `prov manifest` to report, and the
                        // listing leaves it out (`SiteOptions::published_files`).
                        if let Some(attachment) =
                            weigh_attachment(ws, opts, &canonical, anchor).await
                        {
                            attachments.push(attachment);
                        }
                    }
                    Some(inline_manifest(&manifest_doc, manifest, anchor, opts.mount))
                }
                None => None,
            };
            // An album picks rows from a manifest by hash (prov's `picks_from`) and
            // publishes as one: a held collection of its picks alone, or the
            // picked files where they are here. Its source is not on the site,
            // and needs not be: who reads an album is the album's audience, not
            // its archive's, which is what an album is for. See [`inline_album`].
            let album = match inlined {
                Some(_) => None,
                None => ws.album(path).await.map_err(|e| Error::Document {
                    path: path.clone(),
                    reason: e.to_string(),
                })?,
            };
            let inlined = match album {
                Some(view) => Some(
                    inline_album(
                        ws,
                        opts,
                        path,
                        &dest_path,
                        view,
                        anchor,
                        &mut seen_attachments,
                        &mut attachments,
                    )
                    .await,
                ),
                None => inlined,
            };

            // Refused here rather than when it was filtered, so the first document
            // to fail is the one reported.
            let Prose {
                body: filtered_body,
                refs: body_refs,
            } = prose?;

            // The registry id when present, else the document's own frontmatter
            // `id` (authoritative under `id_storage: both`/`frontmatter`, or when an
            // imported vault's registry is stale).
            let id = opts.id_by_path.get(path).cloned().or_else(|| {
                parsed
                    .meta
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            });

            // Strip the keys that must not travel — a collected source is
            // routinely served publicly — and then let the caller add its own. The
            // document on disk is never touched; this shapes the collected copy
            // only. Re-fenced as YAML regardless of the source document's own
            // carrier archetype, because that is the one carrier every consumer of a
            // collected source can read.
            let mut source_fm = parsed
                .meta
                .as_mapping()
                .cloned()
                .unwrap_or_else(prov::meta::Mapping::new);
            for key in opts.strip_keys {
                source_fm.shift_remove(*key);
            }
            if own_page == Some(path.as_path()) {
                for key in OWN_PAGE_SETTINGS {
                    source_fm.shift_remove(*key);
                }
            }
            // In place, so a caller that stripped `manifest` keeps it stripped.
            // An album has no `manifest` of its own, and takes one: its link to
            // the archive, and the archive's digests, stay home.
            let is_album = source_fm.contains_key(prov::prov_graph::album::PICKS_FROM_KEY);
            if is_album {
                source_fm.shift_remove(prov::prov_graph::album::PICKS_FROM_KEY);
                source_fm.shift_remove(prov::prov_graph::album::PICKS_KEY);
                if !opts.strip_keys.contains(&MANIFEST_KEY) {
                    source_fm.insert(MANIFEST_KEY.into(), prov::meta::Value::Null);
                }
            }
            if let Some(inlined) = inlined
                && let Some(slot) = source_fm.get_mut(MANIFEST_KEY)
            {
                *slot = inlined;
            }
            // A mounted collection's front page is the mount's `index.html`, and
            // the render derives a page's destination from its source path and its
            // own `serve_at:` — never from [`SourceFile::dest_path`], which is for a
            // publisher's diff. Claiming the address in the collected frontmatter
            // is what makes a local render, a server-side render of the uploaded
            // source, and the diff all put the page in one place; a front page
            // that already claims somewhere is left with its claim.
            if is_root && !opts.mount.is_empty() && declared_dest(&parsed.meta).is_none() {
                source_fm.insert(
                    "serve_at".into(),
                    prov::meta::Value::String(format!("/{}index.html", opts.mount)),
                );
            }
            opts.stamp.stamp(path, id.as_deref(), &mut source_fm);
            let source_markdown = if source_fm.is_empty() {
                filtered_body.clone()
            } else {
                let yaml = prov::meta::serialize_mapping(&source_fm, prov::MetaFormat::Yaml)
                    .map_err(|e| Error::Document {
                        path: path.clone(),
                        reason: format!("frontmatter cannot be serialized: {e}"),
                    })?;
                format!("---\n{yaml}---\n{filtered_body}")
            };

            let source_rel_path = format!("{}{}", opts.mount, collected_source_path(path, anchor));
            claim_dest(&mut claimed, &dest_path, path)?;

            // Resolve attachment references: local file refs in the (filtered)
            // body + the frontmatter `attachments` list, canonicalized against
            // this document's path via `prov::link`, non-`.md`.
            let mut refs: Vec<String> = Vec::new();
            for raw in body_refs {
                push_canonical_ref(path, &raw, false, anchor, &page_paths, &mut refs);
            }
            // A frontmatter listing is a *statement of intent*: these bytes ship.
            // So it overrides the grammar filter a body scan is subject to — see
            // [`push_canonical_ref`] — which is what makes an `.html` island
            // shippable as an asset at all.
            if let Some(att) = parsed.meta.get("attachments") {
                for raw in att.link_strings() {
                    push_canonical_ref(path, &raw, true, anchor, &page_paths, &mut refs);
                }
            }
            // A page's own `styles:`/`scripts:` are files the site must serve, on
            // exactly an attachment's terms: `plates_render` emits the tags and
            // says so, and copying the file is the caller's — see
            // `plates_render::site::RenderedPage::styles`.
            // A page's `cover:` is a picture the page shows, as an embed is, and
            // ships on an embed's terms: carried by the page, or withheld when its
            // sidecar names who it is for and this site is not among them.
            if let Some(cover) = parsed.meta.get("cover") {
                for raw in cover.link_strings() {
                    push_canonical_ref(path, &raw, false, anchor, &page_paths, &mut refs);
                }
            }
            for key in ["styles", "scripts"] {
                if let Some(listed) = parsed.meta.get(key) {
                    for raw in listed.link_strings() {
                        push_canonical_ref(path, &raw, true, anchor, &page_paths, &mut refs);
                    }
                }
            }

            for canonical in refs {
                if !seen_attachments.insert(canonical.clone()) {
                    continue;
                }
                // A referenced file is a node when a sidecar describes it, and a
                // node the plan did not admit is treated as a linked page the plan
                // did not admit is: not published, and the reference to it marked
                // rather than left to 404. Only a sidecar that *says* who the file
                // is for is refused — one that declares nothing under the gate's
                // field is carried by the page that embeds it, which is every
                // attachment made before a sidecar could say.
                if let Some(sidecar) = describing_sidecar(ws, Path::new(&canonical)).await
                    && !page_paths.contains(sidecar.path.as_path())
                    && sidecar.declares(opts.gate_field)
                {
                    withheld.push(rebased_dest(opts, &canonical, anchor));
                    continue;
                }
                // A manifest node a page names — an album an `::album{src="…"}`
                // draws in place, whose `src="…"` the attribute scan reads like any
                // other — is a document, not a file to ship. Admitted, it is one of
                // the site's pages and never reached this loop; held back, it is
                // withheld like a page the plan did not admit, rather than shipped
                // as the raw record of an album its reader may not see.
                if is_manifest_node(ws, Path::new(&canonical)).await {
                    withheld.push(rebased_dest(opts, &canonical, anchor));
                    continue;
                }
                if let Some(attachment) = weigh_attachment(ws, opts, &canonical, anchor).await {
                    attachments.push(attachment);
                }
                // Missing/unreadable attachment: skip. Best-effort on purpose — a
                // broken reference should not fail a whole build. (A file the memo
                // says is held elsewhere is not missing; `weigh` describes it.)
            }

            sources.push(SourceFile {
                source_markdown,
                source_rel_path,
                dest_path,
                id,
                // A mounted collection's front page fronts the mount, not the site.
                is_index: is_root && opts.mount.is_empty(),
                inbound: site_inbound(
                    opts.backlinks.get(path).map_or(&[][..], Vec::as_slice),
                    &page_paths,
                    anchor,
                    opts.mount,
                ),
                outbound: relations.remove(path.as_path()).unwrap_or_default(),
            });
        }
    }

    let outline = match opts.spanning_root {
        Some(root) => outline_of(ws, root, anchor, opts.mount).await?,
        None => Vec::new(),
    };

    Ok(CollectedSite {
        sources,
        attachments,
        withheld,
        outline,
        // Set by `collect_site` when the front page turned out to be a covered
        // directory; nothing collected here can supply one.
        verbatim_front_page: false,
    })
}

/// How many documents are gathered together; see [`gather`].
const STRETCH: usize = 512;

/// One document's body as this site publishes it, and what it refers to.
struct Prose {
    /// Filtered to the site's readers, its cards and `id:` links retargeted.
    body: String,
    /// The local files `body` names, as [`extract_local_file_refs`] finds them.
    refs: Vec<String>,
}

/// Each of `docs` read, with its body as it leaves.
///
/// Everything here is a question of one document alone, which is why it can be
/// asked of many at once, ahead of the loop that has to take them in order.
/// The parsing is the cost, so each step hands the next the parse it made:
/// a body is parsed once for its references, and again only when retargeting
/// one changed it.
///
/// A document that fails is returned as its failure, in its place.
async fn gather<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    docs: &[(PathBuf, bool)],
    anchor: &Path,
    opts: &CollectOptions<'_>,
    readers: &[&str],
    pages: &HashSet<&Path>,
    path_by_id: &HashMap<&str, &Path>,
) -> Vec<Result<(prov::Document, Result<Prose>)>> {
    // Through the graph, not `read_document`: inside the read scope
    // `collect_all` holds, each document was already read and parsed by the
    // walk that decided it belongs here, and prov's memo remembers the
    // *parsed* form. Reading it again by hand — which is what this used to
    // do — bought a second `Document::parse` of every published document,
    // and a third, fourth, … for every site after the first.
    let mut read = Vec::with_capacity(docs.len());
    for (path, _) in docs {
        read.push(
            ws.graph()
                .document(path)
                .await
                .map_err(|e| Error::Document {
                    path: path.clone(),
                    reason: e.to_string(),
                }),
        );
    }

    // Which *parts* of each document leave. The plan already decided that
    // the document does; this reads the same audience, and what it reads,
    // against the regions inside it, in the document's own grammar.
    //
    // A failure here is fatal to the collection rather than skipped: the
    // filter refuses only when it could not account for a region, and the
    // body it could not account for is the one carrying somebody's private
    // paragraph. Publishing the rest of the site without it would be the
    // one outcome worse than not publishing.
    let bodies: Vec<(&Path, &str)> = docs
        .iter()
        .zip(&read)
        .map(|((path, _), doc)| {
            let body = doc.as_ref().map_or("", |doc| doc.body.as_str());
            (path.as_path(), body)
        })
        .collect();
    let filtered: Vec<Result<_>> = each(bodies, |(path, body)| {
        let format =
            prov::ContentFormat::from_extension(path).unwrap_or(prov::ContentFormat::Markdown);
        let body = filter_body(body, format, Audience::Only(readers)).map_err(|reason| {
            Error::Visibility {
                path: path.to_path_buf(),
                reason: reason.to_string(),
            }
        })?;
        let scan = scan_references(path, &body);
        Ok((path, body, scan))
    });

    let mut retargeted = Vec::with_capacity(filtered.len());
    for one in filtered {
        let (path, mut body, mut scan) = match one {
            Ok(one) => one,
            Err(e) => {
                retargeted.push(Err(e));
                continue;
            }
        };
        // A reference to an attachment card that means its bytes names the
        // payload instead, so the scan below collects (or withholds) the file
        // and the render draws it. Before the id rewrite, which would land it
        // on the card's page.
        let links = scan.as_ref().map_or(&[][..], |scan| &scan.links);
        if let Some(changed) =
            retarget_cards(ws, path, &body, links, anchor, pages, path_by_id).await
        {
            scan = scan_references(path, &changed);
            body = changed;
        }
        // Then say where each `id:` link lands, in the coordinates the render
        // resolves links in. After the filter, so a link inside a region this
        // audience does not see is never looked up; before the reference scan,
        // which reads paths and would otherwise pass every id link over.
        let links = scan.as_ref().map_or(&[][..], |scan| &scan.links);
        let rewritten = rewrite_id_links(&body, links, opts.id_links);
        retargeted.push(Ok(match rewritten {
            Some(changed) => (path, changed, None),
            None => (path, body, Some(scan)),
        }));
    }

    let prose = each(retargeted, |one| {
        let (path, body, scan) = one?;
        let scan = scan.unwrap_or_else(|| scan_references(path, &body));
        let refs = scan.map_or_else(Vec::new, |scan| extract_local_file_refs(&body, &scan));
        Ok(Prose { body, refs })
    });

    read.into_iter()
        .zip(prose)
        .map(|(doc, prose)| doc.map(|doc| (doc, prose)))
        .collect()
}

/// `work` done to each of `items`, the answers in their order: on every core
/// where the `parallel` feature asks for it and there are threads to use.
fn each<T: Send, R: Send>(items: Vec<T>, work: impl Fn(T) -> R + Sync + Send) -> Vec<R> {
    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    {
        use rayon::prelude::*;
        items.into_par_iter().map(work).collect()
    }
    #[cfg(not(all(feature = "parallel", not(target_family = "wasm"))))]
    {
        items.into_iter().map(work).collect()
    }
}

/// The links and the code of `body`, or `None` for one that holds no reference
/// of any kind this site reads, which is not parsed.
///
/// Every link is a `[[…]]` or a `[label](target)`, and everything
/// [`extract_local_file_refs`] reads besides is a `(path)` or an attribute.
fn scan_references(doc: &Path, body: &str) -> Option<prov::link::BodyScan> {
    ["[[", "(", "src=\"", "href=\"", "srcset=\""]
        .iter()
        .any(|opening| body.contains(opening))
        .then(|| prov::link::scan_body(doc, body))
}

/// Where a document's collected *source* publishes, in site coordinates:
/// rebased onto the anchor, sanitized, and keeping its own grammar's extension
/// normalized to the canonical spelling (`.markdown` → `.md`, `.djot` → `.dj`,
/// `.htm` → `.html`).
///
/// The extension is load-bearing rather than cosmetic: `plates_render` reads a
/// body's format off it — so flattening every source to `.md`, as this did when
/// markdown was the only grammar, would hand the renderer a Djot body and tell
/// it to parse it as Markdown.
///
/// Named once because two things depend on giving one document one name: the
/// source it is collected as, and every [`SourceFile::backlinks`] entry that
/// points at it. A second spelling of this rule is a link that resolves in one
/// place and not the other.
pub(crate) fn collected_source_path(path: &Path, anchor: &Path) -> String {
    let ext = prov::ContentFormat::from_extension(path)
        .unwrap_or(prov::ContentFormat::Markdown)
        .extension();
    sanitize_rel_path(&rebase(path, anchor), ext)
}

/// The inbound links one document may publish: the archive's, narrowed to the
/// documents this site admits, in this site's coordinates, each carrying the
/// relation it is written in.
///
/// **`admitted` is the disclosure control.** The map handed in is the vault's
/// whole inverted census, so a private note linking to a public one is in it,
/// and a page that listed its inbound links unfiltered would name that note by
/// path and — once the render resolves it — by title. Intersecting with the
/// plan's own set is what stops it, and it is done here rather than downstream
/// because this is the last layer that knows which documents the gate refused.
///
/// The relation's *name* travels with the edge and is never interpreted: a vault
/// declares its own vocabulary, so `sequel` and `translation-of` reach a
/// template on exactly the terms `contents` does.
///
/// prov counts *link sites* — a document that names this one in a relation and
/// again in a sentence appears twice — and a reader wants each of those once, so
/// the result is deduplicated per relation. Sorted, because a rendered page is a
/// build artifact and two builds of one archive have to agree.
fn site_inbound(
    inbound: &[prov::Backlink],
    admitted: &HashSet<&Path>,
    anchor: &Path,
    mount: &str,
) -> Vec<plates_render::LinkEdge> {
    let mut out: Vec<plates_render::LinkEdge> = inbound
        .iter()
        .filter(|link| admitted.contains(link.source.as_path()))
        .map(|link| plates_render::LinkEdge {
            relation: relation_name(&link.site),
            path: format!("{mount}{}", collected_source_path(&link.source, anchor)),
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// What each document links *out* to through a relation, keyed by the document
/// that writes it — the census read forwards, where [`site_inbound`] reads its
/// inversion.
///
/// Built once per collection rather than per page: the census is the whole
/// archive's, so scanning it inside the document loop would cost one pass over
/// every link in the vault per published page.
///
/// **Both ends are checked against `admitted`**, and the target end is the one
/// that is new. An edge whose source is withheld never reaches a page anyway;
/// an edge whose *target* is withheld would publish the private document's path,
/// and its title, on the public page that names it — which is the same
/// disclosure as an unfiltered backlink, arriving from the other direction.
///
/// A link written in prose is passed over: it carries no relation to file it
/// under, and gathering those under a reserved name would take a name a vault is
/// entitled to declare.
fn site_relations<'a>(
    census: &'a [prov::CensusEntry],
    admitted: &HashSet<&Path>,
    anchor: &Path,
    mount: &str,
) -> HashMap<&'a Path, Vec<plates_render::LinkEdge>> {
    let mut out: HashMap<&Path, Vec<plates_render::LinkEdge>> = HashMap::new();
    for entry in census {
        let Some(relation) = relation_name(&entry.site) else {
            continue;
        };
        let Some(target) = entry.resolution.resolved_path() else {
            continue;
        };
        if !admitted.contains(entry.source.as_path()) || !admitted.contains(target.as_path()) {
            continue;
        }
        out.entry(entry.source.as_path())
            .or_default()
            .push(plates_render::LinkEdge {
                relation: Some(relation),
                path: format!("{mount}{}", collected_source_path(target, anchor)),
            });
    }
    for edges in out.values_mut() {
        edges.sort();
        edges.dedup();
    }
    out
}

/// The relation a link site names, or `None` for a link written in prose or
/// held by a path-valued field (`type: ref`), which is a link and not a
/// relation.
fn relation_name(site: &prov::LinkSite) -> Option<String> {
    site.relation().map(str::to_owned)
}

/// The archive's spanning outline from `root`, in the coordinates the collected
/// sources are written in.
///
/// prov materializes the tree through the relation the workspace *configures*
/// (`spanning:`), which is the whole point of asking it rather than reading
/// `contents:` here: a vault that names some other relation as its spine has
/// always had a hierarchy, and it was the layer above that could not see it.
///
/// The whole tree is kept, unpruned — nodes for documents this site does not
/// publish included. Pruning is the render layer's, and it needs the interior
/// nodes to do it: a published entry under a private parent hoists to the
/// nearest *published* ancestor, which is a question about the shape above it.
async fn outline_of<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    root: &Path,
    anchor: &Path,
    mount: &str,
) -> Result<Vec<plates_render::OutlineNode>> {
    let tree = ws.tree(root).await.map_err(|e| Error::Document {
        path: root.to_path_buf(),
        reason: e.to_string(),
    })?;
    Ok(vec![outline_node(&tree, anchor, mount)])
}

/// One prov node as the render layer's, named through
/// [`collected_source_path`] — the same rule the source it points at was named
/// by, because the two coordinates have to be one string or a node matches no
/// page and its whole subtree hoists away.
///
/// A node whose target is missing, unreadable, cyclic or foreign keeps its path
/// and is carried across like any other. It names no page this site publishes,
/// so it prunes on arrival; deciding *here* which kinds could never match would
/// be this layer guessing at the render layer's set.
pub(crate) fn outline_node(
    node: &prov::Node,
    anchor: &Path,
    mount: &str,
) -> plates_render::OutlineNode {
    plates_render::OutlineNode {
        path: format!("{mount}{}", collected_source_path(&node.path, anchor)),
        label: node.label.clone(),
        children: node
            .children
            .iter()
            .map(|child| outline_node(child, anchor, mount))
            .collect(),
    }
}

/// Retarget every id-form body link in `body` that `links` can answer, to the
/// site-root-absolute source path it names — locator kept, wrapper kept,
/// everything else byte-for-byte as it was.
///
/// Right-to-left so each span stays valid as earlier ones are replaced, the
/// same discipline prov's own rewrites keep. `found` is the links of `body`, and
/// `None` a body no link changes.
fn rewrite_id_links(body: &str, found: &[BodyLink], links: &dyn IdLinks) -> Option<String> {
    let mut out: Option<String> = None;
    for bl in found.iter().rev() {
        let landed = match bl.link.id_ref() {
            Some(prov::link::IdRef::Local(id)) => links.resolve(None, id.as_str()),
            Some(prov::link::IdRef::Foreign { workspace, id }) => {
                links.resolve(Some(&workspace), id.as_str())
            }
            _ => None,
        };
        let Some(target) = landed else { continue };
        let retargeted = bl.link.clone().with_path(target).render();
        out.get_or_insert_with(|| body.to_string())
            .replace_range(bl.span.clone(), &retargeted);
    }
    out
}

/// Retarget every body reference to an attachment card that stands for the
/// card's bytes to the payload itself, written relative to `doc` — locator
/// kept, wrapper kept, as [`rewrite_id_links`] does, and `None` when there is
/// none.
///
/// A card is the node, so an `id:` reference resolves to the sidecar
/// (`photo.jpg.yaml`), and a path may name it directly. That is right for a
/// link to a card this site publishes, which lands on the card's page. It is
/// wrong for an embed, `![](id:…)`, which draws the picture, and for a link to
/// a card the site does not publish, which has no page to land on. Both mean
/// the payload, as prov's `resolve_payload` reads them, and once they say so
/// the reference scan collects the file, or withholds it, on the terms a
/// reference by the payload's own path gets.
///
/// Local references only: a foreign card's payload is its own workspace's.
async fn retarget_cards<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    doc: &Path,
    body: &str,
    found: &[BodyLink],
    anchor: &Path,
    pages: &HashSet<&Path>,
    path_by_id: &HashMap<&str, &Path>,
) -> Option<String> {
    let mut out: Option<String> = None;
    for bl in found.iter().rev() {
        let card = match bl.link.id_ref() {
            Some(prov::link::IdRef::Local(id)) => {
                path_by_id.get(id.as_str()).map(|p| p.to_path_buf())
            }
            Some(prov::link::IdRef::Foreign { workspace, id })
                if !ws.workspace_id().is_empty() && workspace == ws.workspace_id() =>
            {
                path_by_id.get(id.as_str()).map(|p| p.to_path_buf())
            }
            Some(_) => None,
            None if bl.link.is_path_target() => {
                Some(canonical_target(doc, &bl.link.target, anchor))
            }
            None => None,
        };
        let Some(card) = card else { continue };
        if !bl.image && pages.contains(card.as_path()) {
            continue;
        }
        let Some(payload) = ws.attachment_payload(&card).await else {
            continue;
        };
        let from = doc.parent().unwrap_or(Path::new(""));
        let retargeted = bl
            .link
            .clone()
            .with_path(prov::link::relative(from, &payload))
            .render();
        out.get_or_insert_with(|| body.to_string())
            .replace_range(bl.span.clone(), &retargeted);
    }
    out
}

/// The destination a document's frontmatter `serve_at:` claims, or `None` when
/// it declares none.
///
/// Public so a caller answering the same question answers it the same way — a
/// preview quoting a path a build would not write is a review of a different
/// build.
pub fn declared_dest(meta: &prov::meta::Value) -> Option<String> {
    plates_render::serve_at_dest(meta.get("serve_at")?.as_str()?)
}

/// Record that `path` publishes at `dest`, refusing a destination another
/// document in this site has already claimed.
///
/// Loudly, and naming both documents, because the alternative is what used to
/// happen: two documents resolving to one object key, one of them silently
/// overwriting the other in a published namespace and in a local build alike,
/// with nothing to say which one won. A `serve_at:` makes that reachable on
/// purpose rather than by an accident of sanitization, so it is now an error at
/// the point the claim is made — before anything is uploaded.
fn claim_dest(claimed: &mut HashMap<String, PathBuf>, dest: &str, path: &Path) -> Result<()> {
    match claimed.get(dest) {
        Some(first) => Err(Error::DestinationClaimedTwice {
            dest: dest.to_string(),
            first: first.clone(),
            second: path.to_path_buf(),
        }),
        None => {
            claimed.insert(dest.to_string(), path.to_path_buf());
            Ok(())
        }
    }
}

/// Describe the attachment at workspace-relative `canonical` for the diff,
/// published under that same path.
///
/// The sidecar that describes the file at `payload`, if one does: the
/// `<payload>.<ext>` convention probed, and the `content` pointer confirming
/// the hit ([`prov::prov_graph::graph::Graph::sidecar_claims`]).
struct DescribingSidecar {
    path: PathBuf,
    meta: prov::Mapping,
}

impl DescribingSidecar {
    /// Whether the sidecar says who its file is for — declares anything at all
    /// under the gate's `field`.
    fn declares(&self, field: &str) -> bool {
        self.meta.get(field).is_some()
    }
}

/// Whether the file at `path` is a manifest node: a whole-file document that
/// declares `manifest:`. Decided by extension before anything is read.
async fn is_manifest_node<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    path: &Path,
) -> bool {
    if prov::document::whole_file_format(path).is_none() {
        return false;
    }
    ws.graph()
        .document(path)
        .await
        .is_ok_and(|doc| doc.meta.get(MANIFEST_KEY).is_some())
}

async fn describing_sidecar<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    payload: &Path,
) -> Option<DescribingSidecar> {
    for candidate in prov::prov_graph::graph::sidecar_candidates(payload) {
        if ws.graph().sidecar_claims(&candidate, payload).await {
            let meta = ws
                .graph()
                .document(&candidate)
                .await
                .ok()?
                .meta
                .as_mapping()
                .cloned()
                .unwrap_or_default();
            return Some(DescribingSidecar {
                path: candidate,
                meta,
            });
        }
    }
    None
}

/// Where the file at workspace-relative `canonical` *would* have published —
/// the same coordinates [`weigh_attachment`] gives a shipped one — so a
/// renderer can recognise a reference to it.
fn rebased_dest(opts: &CollectOptions<'_>, canonical: &str, anchor: &Path) -> String {
    format!(
        "{}{}",
        opts.mount,
        rebase(Path::new(canonical), anchor)
            .to_string_lossy()
            .replace('\\', "/")
    )
}

/// The two coordinates coincide for a site anchored at the vault root: a body
/// pointing at `img/scan.jpg` means the site should serve it at `img/scan.jpg`.
/// They part company under an anchor — `www/logo.png` is served at `logo.png` —
/// which is the same rebasing a covered directory has always had. See [`weigh`],
/// which this defers to.
async fn weigh_attachment<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    opts: &CollectOptions<'_>,
    canonical: &str,
    anchor: &Path,
) -> Option<Attachment> {
    let source = PathBuf::from(canonical);
    let dest_rel = format!(
        "{}{}",
        opts.mount,
        rebase(&source, anchor).to_string_lossy().replace('\\', "/")
    );
    weigh(ws, opts, dest_rel, source).await
}

/// Describe the file at workspace-relative `source`, to be published at
/// `dest_rel`: its size, its digest, and its bytes **only if they had to be
/// read**.
///
/// The stat is unavoidable — it is what says the file is there at all, and what
/// a remembered digest is validated against. The read is what this avoids: when
/// the memo recognizes the file at that stat, a diff has everything it needs
/// and the payload stays on disk. That is the whole optimization, and on an
/// archive whose attachments outweigh its prose by two orders of magnitude it
/// is most of what a preview costs.
///
/// The digest is remembered against `source`, not `dest_rel`: the memo is about
/// a file on disk, and the same file published under two names must not be
/// hashed twice.
///
/// A file the stat finds **nothing** at is not yet given up on. The memo is
/// asked whether this workspace has it somewhere else
/// ([`DigestMemo::elsewhere`]) — a photograph a phone left in the cloud — and
/// one it describes is collected exactly as a recalled file is: its digest, its
/// length, no bytes. Skipping it instead is what used to make a publish from
/// such a device prune the photograph from a site it was still part of. The
/// order is the point: the stat comes first, so a file that is here is always
/// weighed from the disk, whatever the memo believes.
///
/// `None` for a file that is neither here nor described as elsewhere, or that
/// cannot be stat'ed or read for any reason other than its absence — the caller
/// skips it, as it always has. A stat that *fails*, rather than finding
/// nothing, is not a question about where the file is, and an answer from the
/// memo would paper over a disk that is refusing to say.
async fn weigh<FS: Storage + Clone, Id, Ix: IdIndex>(
    ws: &Workspace<FS, Id, Ix>,
    opts: &CollectOptions<'_>,
    dest_rel: String,
    source: PathBuf,
) -> Option<Attachment> {
    let abs = ws.fs_path(&source);
    let mime_type = mime_type_from_ext(&source);
    let meta = match ws.fs().metadata(&abs).await {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Not remembered afterwards: there is no stat to validate a
            // remembered digest against, and the memo already knows.
            let Elsewhere { hash, len } = opts.digests.elsewhere(&source)?;
            return Some(Attachment {
                dest_rel,
                source_path: source,
                hash,
                len,
                bytes: None,
                mime_type,
            });
        }
        Err(_) => return None,
    };
    let mtime = digest::mtime_ms(&meta);

    if let Some(hash) = opts.digests.recall(&source, meta.len(), mtime) {
        return Some(Attachment {
            dest_rel,
            source_path: source,
            hash,
            len: meta.len(),
            bytes: None,
            mime_type,
        });
    }

    // Nothing remembered: read it, hash it, and say so — so the next preview of
    // this same unchanged file costs a stat.
    let bytes = ws.fs().read(&abs).await.ok()?;
    let hash = (opts.digest)(&bytes);
    opts.digests.remember(&source, meta.len(), mtime, &hash);
    Some(Attachment {
        dest_rel,
        source_path: source,
        hash,
        // The file's own length, not the stat's: a file that grew between the
        // two is described by what was actually read and hashed.
        len: bytes.len() as u64,
        bytes: Some(bytes),
        mime_type,
    })
}

/// Parse `raw` as a link, resolve it against `doc` (workspace-relative
/// coordinates) via `prov::link::resolve`, and push the canonical path onto
/// `out` when it is not itself a link to another *document* (i.e. it's an
/// attachment, not another page).
///
/// "Document" is [`prov::ContentFormat`]'s judgement rather than a `.md` test,
/// so a link to a `.dj` or `.html` page is recognized as a page. Getting this
/// wrong is not cosmetic: a sibling `.dj` note would be collected as an
/// *attachment* and uploaded a second time as an opaque blob.
///
/// `explicit` lifts that filter, for a reference the author **listed** rather
/// than one a body scan found. The two are different claims. A body scan reads
/// every `(path)` in the prose, so treating a link to a sibling page as an asset
/// would republish that page as bytes; a frontmatter `attachments:` entry names
/// one file on purpose, and the file whose extension the filter objects to is
/// usually the whole point — a hand-authored `.html` island, loaded in an
/// `<iframe>`, which has to ship verbatim or not at all.
///
/// `pages` is what the site publishes as rendered documents, and it bounds the
/// lift: a listed file that is *also* one of this site's pages stays a page.
/// Nothing sensible comes of publishing one document twice, once rendered and
/// once as opaque bytes at a key the render is about to write over.
fn push_canonical_ref(
    doc: &Path,
    raw: &str,
    explicit: bool,
    anchor: &Path,
    pages: &HashSet<&Path>,
    out: &mut Vec<String>,
) {
    let link = prov::link::Link::parse(raw);
    let canonical = canonical_target(doc, &link.target, anchor);
    if pages.contains(canonical.as_path()) {
        return;
    }
    if explicit || prov::ContentFormat::from_extension(&canonical).is_none() {
        out.push(canonical.to_string_lossy().into_owned());
    }
}

/// The workspace-relative path a body's path `target`, written in `doc`, names.
fn canonical_target(doc: &Path, target: &str, anchor: &Path) -> PathBuf {
    let canonical = prov::link::resolve(doc, target);
    // A leading `/` means *the site's root*, which under an anchor is not the
    // vault's. `prov::link::resolve` reads it as vault-relative, correctly for
    // prov's own purposes, and `plates_render` reads it as site-relative,
    // correctly for a page that will be served — so the anchor is put back here
    // rather than letting the two disagree about which `/logo.png` is meant.
    // A vault-rooted site anchors at `""`, where this is a no-op.
    if target.starts_with('/') && !anchor.as_os_str().is_empty() {
        return anchor.join(canonical);
    }
    canonical
}

/// Sanitize each component of a relative path and set its extension. Mirrors
/// the publish dest-filename sanitization (keep alphanumerics, spaces, `-`,
/// `_`, `.`). Public so a caller shaping a destination of its own does not
/// duplicate the rule.
///
/// This is the *source* key's shaping, and deliberately nothing more: it keeps
/// the path it is given, whatever its stem. A document's **destination** is
/// [`plates_render::output_filename`], which applies one rule this does not —
/// a folder note publishes as its directory's `index.html` — and a caller
/// after an address wants that one.
pub fn sanitize_rel_path(rel: &Path, ext: &str) -> String {
    let with_ext = rel.with_extension(ext);
    let sanitized: PathBuf = with_ext
        .components()
        .map(|c| match c {
            std::path::Component::Normal(s) => {
                std::ffi::OsString::from(sanitize_component(&s.to_string_lossy()))
            }
            other => other.as_os_str().to_owned(),
        })
        .collect();
    sanitized.to_string_lossy().into_owned()
}

pub fn sanitize_component(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_' || *c == '.')
        .collect()
}

/// Whether a reference points at a local file (not external URL/anchor/scheme)
/// and has a file extension.
fn is_local_file_ref(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    if path.starts_with("http://")
        || path.starts_with("https://")
        || path.starts_with('#')
        || path.starts_with("mailto:")
        || path.starts_with("data:")
        || path.starts_with("javascript:")
    {
        return false;
    }
    let filename = path.rsplit('/').next().unwrap_or(path);
    filename.contains('.')
}

/// Push `path` if it names a local file and is not already listed. Deduplicating
/// here is what lets the three scans below overlap freely — a `[a](x.png)` is
/// seen by both the parser and the paren scan, and one attachment is meant.
fn push_if_local(paths: &mut Vec<String>, path: &str) {
    if is_local_file_ref(path) && !paths.iter().any(|seen| seen == path) {
        paths.push(path.to_string());
    }
}

/// The runs of `body` outside `spans` (sorted, not necessarily disjoint), in
/// source order. Offsets are dropped: every caller here wants the *text* to
/// scan, never a position in the original.
fn runs_outside<'a>(body: &'a str, spans: &[std::ops::Range<usize>]) -> Vec<&'a str> {
    let mut runs = Vec::new();
    let mut cursor = 0;
    for span in spans {
        if cursor < span.start {
            runs.push(&body[cursor..span.start]);
        }
        cursor = cursor.max(span.end);
    }
    if cursor < body.len() {
        runs.push(&body[cursor..]);
    }
    runs
}

/// Whether a span [`prov::code_spans`] reported is one of `twig`'s *raw HTML*
/// nodes rather than one of its code nodes.
///
/// The two arrive under one kind set and want opposite treatment: a fence is
/// prose about markup, an island is markup, and the attribute scan below exists
/// for the island. Nothing in prov's API separates them, so they are told apart
/// by how the span opens — markdown raw HTML opens on `<`, djot raw carries an
/// `=format` marker on its fence (`` ```=html ``) or after its verbatim span
/// (`` `…`{=html} ``), and every code node is a bare fence, a bare backtick run,
/// or an indented line. A misjudgement here can only re-admit a span the scan
/// used to read anyway, never hide one.
fn is_raw_html_span(body: &str, span: &std::ops::Range<usize>) -> bool {
    let text = &body[span.clone()];
    let after_fence = text.trim_start_matches(['`', '~']);
    text.starts_with('<')
        || body[span.end..].starts_with("{=")
        || (after_fence.len() < text.len() && after_fence.trim_start_matches(' ').starts_with('='))
}

/// Extract local file reference paths from a document body: link targets and
/// HTML `src`/`href`/`srcset` attributes.
///
/// Code-aware, which is the contract that matters: a `(img/a.png)` shown inside
/// a fenced block or an inline code span is documentation, not a reference, and
/// shipping the file it names was a bug. `twig` draws the line — through
/// [`prov::link::scan_body`], whose links are the wikilinks and the parsed
/// markdown/djot links, and whose code spans mask the two scans prov has no
/// equivalent of.
///
/// Those two stay lexical for reasons that are not going away. Twig calls
/// `![alt](path)` an *Image*, not a Link, so the paren scan is what sees the
/// commonest attachment there is; and no parser reports HTML attributes, so an
/// `<img src="…">` island — the whole reason an HTML body needs nothing added
/// here — is found by looking for the attribute. Both are held to the code mask
/// instead, which is where grammar-blindness was actually costing something.
///
/// An HTML body has no code mask (twig reports no code nodes for it) and no
/// parsed links, so it is scanned whole, exactly as before.
///
/// `scan` is `body`'s links and code, from the one parse both are read off.
fn extract_local_file_refs(body: &str, scan: &prov::link::BodyScan) -> Vec<String> {
    let mut paths = Vec::new();
    let code = &scan.code;

    // Markdown and Djot both spell a link target `(path)`; an image is only ever
    // spelled that way. Run per non-code run so a `(` in a fence can never pair
    // with a `)` in the prose after it.
    for run in runs_outside(body, code) {
        let mut remaining = run;
        while let Some(paren_pos) = remaining.find('(') {
            remaining = &remaining[paren_pos + 1..];
            if let Some(close) = remaining.find(')') {
                push_if_local(&mut paths, remaining[..close].trim());
                remaining = &remaining[close + 1..];
            } else {
                break;
            }
        }
    }

    for found in &scan.links {
        push_if_local(&mut paths, found.link.target.trim());
    }

    let attribute_text: Vec<&str> = runs_outside(
        body,
        &code
            .iter()
            .filter(|span| !is_raw_html_span(body, span))
            .cloned()
            .collect::<Vec<_>>(),
    );
    for marker in &["src=\"", "href=\""] {
        for run in &attribute_text {
            let mut remaining = *run;
            while let Some(pos) = remaining.find(marker) {
                remaining = &remaining[pos + marker.len()..];
                if let Some(end) = remaining.find('"') {
                    push_if_local(&mut paths, remaining[..end].trim());
                    remaining = &remaining[end + 1..];
                } else {
                    break;
                }
            }
        }
    }

    for run in &attribute_text {
        let mut remaining = *run;
        while let Some(pos) = remaining.find("srcset=\"") {
            remaining = &remaining[pos + "srcset=\"".len()..];
            if let Some(end) = remaining.find('"') {
                for candidate in remaining[..end].split(',') {
                    let path = candidate.split_whitespace().next().unwrap_or("");
                    push_if_local(&mut paths, path);
                }
                remaining = &remaining[end + 1..];
            } else {
                break;
            }
        }
    }

    paths
}

/// Guess a content type from a file extension.
pub fn mime_type_from_ext(path: &Path) -> String {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("html" | "htm") => "text/html",
        // A page's own `styles:`/`scripts:` publish as attachments, and a
        // browser will not apply a stylesheet served as `application/octet-
        // stream`. The three text types a site is actually built out of are
        // named here for that reason.
        Some("css") => "text/css",
        Some("js" | "mjs") => "text/javascript",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        Some("ico") => "image/x-icon",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        _ => "application/octet-stream",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs_of(doc: &str, body: &str) -> Vec<String> {
        scan_references(Path::new(doc), body)
            .map_or_else(Vec::new, |scan| extract_local_file_refs(body, &scan))
    }

    #[test]
    fn sanitize_rel_path_swaps_ext_and_strips_unsafe() {
        assert_eq!(
            sanitize_rel_path(Path::new("notes/My Note!.md"), "html"),
            "notes/My Note.html"
        );
        assert_eq!(
            sanitize_rel_path(Path::new("notes/My Note!.md"), "md"),
            "notes/My Note.md"
        );
        assert_eq!(
            sanitize_rel_path(Path::new("Welcome.md"), "html"),
            "Welcome.html"
        );
    }

    #[test]
    fn local_file_refs_filter_external_and_extensionless() {
        assert!(is_local_file_ref("img/a.png"));
        assert!(!is_local_file_ref("https://x.com/a.png"));
        assert!(!is_local_file_ref("#anchor"));
        assert!(!is_local_file_ref("just-text"));
    }

    #[test]
    fn extract_refs_from_markdown_and_html() {
        let md = "![a](img/a.png) and <img src=\"b.jpg\"> and [doc](notes/x.md)";
        let refs = refs_of("a.md", md);
        assert!(refs.contains(&"img/a.png".to_string()));
        assert!(refs.contains(&"b.jpg".to_string()));
        assert!(refs.contains(&"notes/x.md".to_string())); // .md filtered later in caller
    }

    /// The bug this scan was code-blind to: a document *about* markup names
    /// files it does not reference, and publishing them shipped bytes nobody
    /// asked for. The reference beside the fence still has to survive, or the
    /// fix would be a worse bug than the one it replaces.
    #[test]
    fn refs_inside_code_are_documentation_not_references() {
        let md = "```\n![x](img/fenced.png)\n<img src=\"fenced.jpg\">\n```\n\n\
                  Inline `(img/inline.png)` and `<img src=\"inline.jpg\">` too.\n\n\
                  ![real](img/real.png) beside <img src=\"real.jpg\">\n";
        let refs = refs_of("a.md", md);
        assert_eq!(refs, ["img/real.png", "real.jpg"], "got {refs:?}");
    }

    /// Djot spells its links and fences the same way, so the same rule holds —
    /// and its raw-HTML island, which twig reports under the code kinds, is
    /// still read for attributes.
    #[test]
    fn djot_code_is_skipped_and_its_raw_html_island_is_not() {
        let dj = "```\n[x](img/fenced.png)\n<img src=\"fenced.jpg\">\n```\n\n\
                  `<img src=\"inline.jpg\">`{=html}\n\n\
                  ```=html\n<img src=\"block.jpg\">\n```\n\n[real](img/real.png)\n";
        let refs = refs_of("a.dj", dj);
        assert!(!refs.contains(&"img/fenced.png".to_string()), "{refs:?}");
        assert!(!refs.contains(&"fenced.jpg".to_string()), "{refs:?}");
        assert!(refs.contains(&"img/real.png".to_string()), "{refs:?}");
        assert!(refs.contains(&"inline.jpg".to_string()), "{refs:?}");
        assert!(refs.contains(&"block.jpg".to_string()), "{refs:?}");
    }

    /// An HTML body has no fences to be blind to, and twig reports no code nodes
    /// for it — so the attribute scan reads the whole thing, as it always did.
    #[test]
    fn an_html_body_is_still_scanned_whole() {
        let html = "<img src=\"a.png\"><a href=\"b.pdf\">x</a>\
                    <img srcset=\"c.png 1x, d.png 2x\">";
        let refs = refs_of("a.html", html);
        assert_eq!(refs, ["a.png", "b.pdf", "c.png", "d.png"], "got {refs:?}");
    }

    /// A wikilink is a reference the paren scan can never see. prov's scanner
    /// reports it, and an Obsidian-dialect vault embeds its images this way.
    #[test]
    fn a_wikilinked_file_is_a_reference() {
        let md = "see ![[img/w.png]] and `[[img/coded.png]]`\n";
        let refs = refs_of("a.md", md);
        assert_eq!(refs, ["img/w.png"], "got {refs:?}");
    }

    #[test]
    fn mime_types() {
        assert_eq!(mime_type_from_ext(Path::new("a.png")), "image/png");
        assert_eq!(mime_type_from_ext(Path::new("a.html")), "text/html");
        assert_eq!(
            mime_type_from_ext(Path::new("a.bin")),
            "application/octet-stream"
        );
    }

    /// The other half of the rule: a *body* link to a sibling page is still a
    /// page. Lifting the filter for a listing must not lift it for prose, or
    /// every cross-reference in a vault would upload its target twice.
    #[test]
    fn a_body_link_to_a_sibling_page_is_not_an_attachment() {
        let pages: HashSet<&Path> = HashSet::new();
        let mut out = Vec::new();
        push_canonical_ref(
            Path::new("a.md"),
            "b.md",
            false,
            Path::new(""),
            &pages,
            &mut out,
        );
        assert!(out.is_empty(), "a scanned document link stays a document");
        push_canonical_ref(
            Path::new("a.md"),
            "b.md",
            true,
            Path::new(""),
            &pages,
            &mut out,
        );
        assert_eq!(out, ["b.md"], "a listed one is a statement of intent");
    }

    /// An outline node names a source in the coordinates the collected sources
    /// are written in — rebased onto the site's anchor, sanitized, carrying the
    /// body's own grammar. If the two spellings ever part company, a node
    /// matches no page and the whole subtree below it hoists away, which is a
    /// site that quietly loses its hierarchy rather than failing.
    #[test]
    fn an_outline_node_is_named_the_way_its_source_is() {
        let node = prov::Node {
            path: PathBuf::from("www/notes/My Note!.md"),
            title: Some("My Note".into()),
            label: Some("The Note".into()),
            kind: prov::NodeKind::Doc,
            children: vec![prov::Node {
                path: PathBuf::from("www/notes/entry.djot"),
                title: None,
                label: None,
                kind: prov::NodeKind::Doc,
                children: Vec::new(),
            }],
        };

        let out = outline_node(&node, Path::new("www"), "");
        assert_eq!(out.path, "notes/My Note.md");
        assert_eq!(out.label.as_deref(), Some("The Note"));
        assert_eq!(
            out.children[0].path, "notes/entry.dj",
            "the canonical spelling of the grammar it is written in"
        );
    }

    /// A listed file that is also one of the site's own pages stays a page.
    /// Publishing it twice would put opaque bytes at a key the render is about
    /// to write over.
    #[test]
    fn a_listed_file_that_is_also_a_page_is_not_double_collected() {
        let island = PathBuf::from("chart.html");
        let pages: HashSet<&Path> = [island.as_path()].into_iter().collect();
        let mut out = Vec::new();
        push_canonical_ref(
            Path::new("a.md"),
            "chart.html",
            true,
            Path::new(""),
            &pages,
            &mut out,
        );
        assert!(out.is_empty());
    }

    /// A page's `:vis` regions are kept for the audience and every audience
    /// it reads: a family site keeps a `.friends` region when the family
    /// reads friends, and drops a `.closest` one, which the family does not.
    #[test]
    fn a_region_for_an_audience_the_site_reads_is_kept() {
        let ws = vault(&[(
            "index.md",
            "---\ntitle: Home\naudience: friends\n---\nMorning.\n\n:::vis{.friends}\nThe party.\n:::\n\n:::vis{.closest}\nThe news.\n:::\n",
        )]);
        let census = prov::block_on(ws.census("index.md")).unwrap();
        let backlinks = prov::block_on(ws.backlinks("index.md")).unwrap();
        let reach = ["friends".to_string(), "public".to_string()];
        let body = |audience: &str, reach: &[String]| {
            let site = prov::block_on(collect_documents(
                &ws,
                &[(PathBuf::from("index.md"), true)],
                Path::new(""),
                &CollectOptions {
                    audience,
                    reach,
                    gate_field: "audience",
                    strip_keys: &[],
                    stamp: &NoStamp,
                    id_by_path: &HashMap::new(),
                    backlinks: &backlinks,
                    census: &census,
                    spanning_root: None,
                    digests: &crate::digest::NoDigests,
                    digest: |_| String::new(),
                    id_links: &NoIdLinks,
                    mount: "",
                },
            ))
            .unwrap();
            site.sources[0].source_markdown.clone()
        };
        let family = body("family", &reach);
        assert!(family.contains("The party."), "{family}");
        assert!(!family.contains("The news."), "{family}");
        let alone = body("family", &[]);
        assert!(!alone.contains("The party."), "{alone}");
    }

    /// A workspace in memory, so the collector can be run against a real
    /// [`prov::Workspace`] — a census, a graph and all — without this crate
    /// growing a dev-dependency or touching a disk.
    fn vault(docs: &[(&str, &str)]) -> Workspace<prov::InMemoryFs> {
        let fs = prov::InMemoryFs::default();
        for (path, text) in docs {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        Workspace::builder(fs).root("/vault").build()
    }

    /// Collect `admitted` out of `ws` with the archive's own census behind it,
    /// forwards and inverted — the shape a real build hands in — keyed by the
    /// name each source is collected under.
    fn collected(
        ws: &Workspace<prov::InMemoryFs>,
        admitted: &[&str],
    ) -> HashMap<String, SourceFile> {
        let census = prov::block_on(ws.census("index.md")).unwrap();
        let backlinks = prov::block_on(ws.backlinks("index.md")).unwrap();
        let docs: Vec<(PathBuf, bool)> = admitted
            .iter()
            .map(|p| (PathBuf::from(p), *p == "index.md"))
            .collect();
        let site = prov::block_on(collect_documents(
            ws,
            &docs,
            Path::new(""),
            &CollectOptions {
                audience: "public",
                reach: &[],
                gate_field: "audience",
                strip_keys: &[],
                stamp: &NoStamp,
                id_by_path: &HashMap::new(),
                backlinks: &backlinks,
                census: &census,
                spanning_root: None,
                digests: &crate::digest::NoDigests,
                digest: |_| String::new(),
                id_links: &NoIdLinks,
                mount: "",
            },
        ))
        .unwrap();
        site.sources
            .into_iter()
            .map(|s| (s.source_rel_path.clone(), s))
            .collect()
    }

    /// The flat union a template reads as `backlinks`: each linking document
    /// once, however many sites it links from. The renderer derives it the same
    /// way, from the same field.
    fn collected_backlinks(
        ws: &Workspace<prov::InMemoryFs>,
        admitted: &[&str],
    ) -> HashMap<String, Vec<String>> {
        collected(ws, admitted)
            .into_iter()
            .map(|(key, source)| {
                let mut paths: Vec<String> =
                    source.inbound.iter().map(|e| e.path.clone()).collect();
                paths.sort();
                paths.dedup();
                (key, paths)
            })
            .collect()
    }

    /// A vault that declares a relation of its own, spanning through
    /// `contents:` so everything is reachable. `sequel`/`prequel` is not a
    /// vocabulary this crate knows — which is the point of the tests below.
    fn sequels(docs: &[(&str, &str)]) -> Workspace<prov::InMemoryFs> {
        let fs = prov::InMemoryFs::default();
        for (path, text) in docs {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        Workspace::builder(fs)
            .root("/vault")
            .relations(
                prov::RelationSet::new()
                    .with(prov::Relation::many("contents").inverse("part_of"))
                    .with(prov::Relation::one("part_of").inverse("contents"))
                    .with(prov::Relation::one("sequel").inverse("prequel"))
                    .with(prov::Relation::one("prequel").inverse("sequel"))
                    .spanning("contents"),
            )
            .build()
    }

    /// Run the collector over `admitted` and hand back whatever it answered —
    /// the half [`collected`] unwraps away, for the tests that are about a
    /// refusal.
    fn try_collect(ws: &Workspace<prov::InMemoryFs>, admitted: &[&str]) -> Result<CollectedSite> {
        let docs: Vec<(PathBuf, bool)> = admitted
            .iter()
            .map(|p| (PathBuf::from(p), *p == "index.md"))
            .collect();
        prov::block_on(collect_documents(
            ws,
            &docs,
            Path::new(""),
            &CollectOptions {
                audience: "public",
                reach: &[],
                gate_field: "audience",
                strip_keys: &[],
                stamp: &NoStamp,
                id_by_path: &HashMap::new(),
                backlinks: &BTreeMap::new(),
                census: &[],
                spanning_root: None,
                digests: &crate::digest::NoDigests,
                digest: |_| String::new(),
                id_links: &NoIdLinks,
                mount: "",
            },
        ))
    }

    /// A folder note publishes as its directory's index, so a reader who asks
    /// for `page/` is answered. Its siblings are shaped the ordinary way, which
    /// is what makes this a rule about one filename rather than about the
    /// directory.
    #[test]
    fn a_folder_note_publishes_as_its_directorys_index() {
        let ws = vault(&[
            (
                "index.md",
                "---\ncontents:\n- page/page.md\n- page/other.md\n- loose.md\n---\nHome.\n",
            ),
            (
                "page/page.md",
                "---\ntitle: Page\npart_of: /index.md\n---\nThe folder's own note.\n",
            ),
            (
                "page/other.md",
                "---\ntitle: Other\npart_of: /index.md\n---\nA sibling.\n",
            ),
            (
                "loose.md",
                "---\ntitle: Loose\npart_of: /index.md\n---\nNo directory above it.\n",
            ),
        ]);

        let sources = collected(
            &ws,
            &["index.md", "page/page.md", "page/other.md", "loose.md"],
        );

        assert_eq!(sources["page/page.md"].dest_path, "page/index.html");
        assert_eq!(
            sources["page/other.md"].dest_path, "page/other.html",
            "a sibling is shaped by the extension swap, as always"
        );
        assert_eq!(
            sources["loose.md"].dest_path, "loose.html",
            "a file with no directory above it is nobody's folder note"
        );
        assert_eq!(
            sources["index.md"].dest_path, "index.html",
            "and the site's front page is its front door either way"
        );
        assert_eq!(
            sources["page/page.md"].source_rel_path, "page/page.md",
            "the source key keeps the name the vault gave it — only the \
             destination moves"
        );
    }

    /// The pair the rule makes reachable: `page/page.md` and `page/index.md`
    /// are the two spellings of one folder's note, and side by side they claim
    /// `page/index.html` twice. Refused by name, before anything is uploaded,
    /// by the same check that catches two `serve_at:` claims.
    #[test]
    fn a_folder_note_beside_an_index_claims_one_destination_twice() {
        let ws = vault(&[
            (
                "index.md",
                "---\ncontents:\n- page/page.md\n- page/index.md\n---\nHome.\n",
            ),
            (
                "page/page.md",
                "---\ntitle: Page\npart_of: /index.md\n---\nOne spelling.\n",
            ),
            (
                "page/index.md",
                "---\ntitle: Index\npart_of: /index.md\n---\nThe other.\n",
            ),
        ]);

        let err = try_collect(&ws, &["index.md", "page/page.md", "page/index.md"])
            .expect_err("two documents cannot share one destination");
        match err {
            Error::DestinationClaimedTwice {
                dest,
                first,
                second,
            } => {
                assert_eq!(dest, "page/index.html");
                assert_eq!(first, PathBuf::from("page/page.md"));
                assert_eq!(second, PathBuf::from("page/index.md"));
            }
            other => panic!("expected a claimed destination, got {other:?}"),
        }
    }

    /// Both halves of prov's census reach the collected source: a frontmatter
    /// relation and a link written in prose are two inbound references to one
    /// document, and the document is named once for them.
    #[test]
    fn a_relation_and_a_body_link_are_one_backlink() {
        let ws = vault(&[
            ("index.md", "---\ncontents:\n- a.md\n- b.md\n---\nHome.\n"),
            (
                "a.md",
                "---\ntitle: Alpha\npart_of: index.md\nrelated:\n- b.md\n---\nAnd again in [prose](b.md).\n",
            ),
            ("b.md", "---\ntitle: Beta\npart_of: index.md\n---\nB.\n"),
        ]);

        let backlinks = collected_backlinks(&ws, &["index.md", "a.md", "b.md"]);

        assert_eq!(
            backlinks["b.md"],
            ["a.md", "index.md"],
            "the relation and the prose link name a.md once; index.md's \
             `contents:` is an inbound reference like any other"
        );
    }

    /// The disclosure control. prov's map is the *vault's*, so a document the
    /// gate refused is in it and links out of it — and the page it links to
    /// must not name it, by path or by anything the render would resolve from
    /// one.
    #[test]
    fn a_linker_this_site_does_not_admit_is_not_named() {
        let ws = vault(&[
            (
                "index.md",
                "---\ncontents:\n- b.md\n- private.md\n---\nHome.\n",
            ),
            ("b.md", "---\ntitle: Beta\npart_of: index.md\n---\nB.\n"),
            (
                "private.md",
                "---\ntitle: Secret\npart_of: index.md\n---\nSee [Beta](b.md).\n",
            ),
        ]);

        // The census sees private.md — it is reachable — which is the point:
        // the filter is doing work rather than agreeing with an empty map.
        let census = prov::block_on(ws.backlinks("index.md")).unwrap();
        assert!(
            census[Path::new("b.md")]
                .iter()
                .any(|l| l.source == Path::new("private.md")),
            "{census:?}"
        );

        let backlinks = collected_backlinks(&ws, &["index.md", "b.md"]);

        assert_eq!(backlinks["b.md"], ["index.md"], "{backlinks:?}");
    }

    /// A relation edge reaches the collected source from **both ends**, under
    /// the name the vault gave it. Nothing here declares what a `sequel` is:
    /// the archive's configuration does, and the census carries the name.
    #[test]
    fn a_typed_relation_reaches_both_ends_of_the_edge() {
        let ws = sequels(&[
            (
                "index.md",
                "---\ntitle: Home\ncontents:\n- one.md\n- two.md\n---\nHome.\n",
            ),
            (
                "one.md",
                "---\ntitle: One\npart_of: index.md\nsequel: two.md\n---\nOne.\n",
            ),
            (
                "two.md",
                "---\ntitle: Two\npart_of: index.md\nprequel: one.md\n---\nTwo.\n",
            ),
        ]);

        let sources = collected(&ws, &["index.md", "one.md", "two.md"]);
        let edge = |relation: &str, path: &str| plates_render::LinkEdge {
            relation: Some(relation.to_string()),
            path: path.to_string(),
        };

        assert!(
            sources["one.md"]
                .outbound
                .contains(&edge("sequel", "two.md")),
            "{:?}",
            sources["one.md"].outbound
        );
        assert!(
            sources["two.md"]
                .inbound
                .contains(&edge("sequel", "one.md")),
            "{:?}",
            sources["two.md"].inbound
        );
        // The spanning relation is a relation like any other: it is in here
        // because the census carries it, and the nav publishes the same shape.
        assert!(
            sources["index.md"]
                .outbound
                .contains(&edge("contents", "one.md")),
            "{:?}",
            sources["index.md"].outbound
        );
    }

    /// The disclosure control, on the edge this feature adds. A relation is two
    /// documents, so **both** ends are checked: a withheld document must not be
    /// named as this page's sequel, and must not name this page as its own.
    #[test]
    fn a_relation_across_the_gate_is_named_from_neither_end() {
        let ws = sequels(&[
            (
                "index.md",
                "---\ntitle: Home\ncontents:\n- public.md\n- private.md\n---\nHome.\n",
            ),
            (
                "public.md",
                "---\ntitle: Public\npart_of: index.md\nsequel: private.md\n---\nP.\n",
            ),
            (
                "private.md",
                "---\ntitle: Secret\npart_of: index.md\nsequel: public.md\n---\nS.\n",
            ),
        ]);

        // The census sees both edges — which is the point: the filter is doing
        // work rather than agreeing with an empty map.
        let census = prov::block_on(ws.census("index.md")).unwrap();
        let sequel_between = |from: &str, to: &str| {
            census.iter().any(|e| {
                e.source == Path::new(from)
                    && matches!(&e.site, prov::LinkSite::Relation { field, .. } if field == "sequel")
                    && e.resolution.resolved_path() == Some(&PathBuf::from(to))
            })
        };
        assert!(sequel_between("public.md", "private.md"), "{census:?}");
        assert!(sequel_between("private.md", "public.md"), "{census:?}");

        let sources = collected(&ws, &["index.md", "public.md"]);
        let public = &sources["public.md"];

        // Its `part_of: index.md` survives — that end is admitted. Its
        // `sequel:` does not, in either direction, and neither does the name.
        assert!(
            public
                .outbound
                .iter()
                .all(|e| e.relation.as_deref() == Some("part_of") && e.path == "index.md"),
            "{:?}",
            public.outbound
        );
        assert!(
            public
                .inbound
                .iter()
                .all(|e| e.relation.as_deref() == Some("contents") && e.path == "index.md"),
            "{:?}",
            public.inbound
        );
        // And index.md's own `contents:` names only the half that publishes.
        assert!(
            !sources["index.md"]
                .outbound
                .iter()
                .any(|e| e.path.contains("private")),
            "{:?}",
            sources["index.md"].outbound
        );
    }

    /// A link written in prose has no relation to be filed under, so it is not
    /// given one — not even a reserved `body`, which is a name a vault is
    /// entitled to declare. It reaches a reader through the inbound union.
    #[test]
    fn a_prose_link_carries_no_relation_name() {
        let ws = sequels(&[
            (
                "index.md",
                "---\ntitle: Home\ncontents:\n- one.md\n- two.md\n---\nHome.\n",
            ),
            (
                "one.md",
                "---\ntitle: One\npart_of: index.md\n---\nSee [Two](two.md).\n",
            ),
            ("two.md", "---\ntitle: Two\npart_of: index.md\n---\nTwo.\n"),
        ]);

        let sources = collected(&ws, &["index.md", "one.md", "two.md"]);

        assert!(
            sources["two.md"]
                .inbound
                .contains(&plates_render::LinkEdge {
                    relation: None,
                    path: "one.md".to_string(),
                }),
            "{:?}",
            sources["two.md"].inbound
        );
        assert!(
            !sources["one.md"]
                .outbound
                .iter()
                .any(|e| e.path == "two.md"),
            "{:?}",
            sources["one.md"].outbound
        );
    }

    /// **Why the outline is asked for rather than read.** This vault's spine is
    /// `sections:`, which it is entitled to be — prov's `spanning:` names the
    /// relation that contains — and nothing in these documents says `contents:`
    /// or `part_of:`. A layer that knew one spelling would see three unrelated
    /// files; what comes back is the tree the archive actually has.
    #[test]
    fn the_outline_follows_the_relation_the_workspace_configures() {
        let fs = prov::InMemoryFs::default();
        for (path, text) in [
            (
                "index.md",
                "---\ntitle: Home\nsections:\n- letters.md\n---\nHome.\n",
            ),
            (
                "letters.md",
                "---\ntitle: Letters\nsections:\n- letters/first.md\n---\nL.\n",
            ),
            ("letters/first.md", "---\ntitle: The First\n---\nDear…\n"),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        let ws = Workspace::builder(fs)
            .root("/vault")
            .relations(
                prov::RelationSet::new()
                    .with(prov::Relation::many("sections"))
                    .spanning("sections"),
            )
            .build();

        let docs: Vec<(PathBuf, bool)> = ["index.md", "letters.md", "letters/first.md"]
            .iter()
            .map(|p| (PathBuf::from(p), *p == "index.md"))
            .collect();
        let site = prov::block_on(collect_documents(
            &ws,
            &docs,
            Path::new(""),
            &CollectOptions {
                audience: "public",
                reach: &[],
                gate_field: "audience",
                strip_keys: &[],
                stamp: &NoStamp,
                id_by_path: &HashMap::new(),
                backlinks: &BTreeMap::new(),
                census: &[],
                spanning_root: Some(Path::new("index.md")),
                digests: &crate::digest::NoDigests,
                digest: |_| String::new(),
                id_links: &NoIdLinks,
                mount: "",
            },
        ))
        .unwrap();

        let root = &site.outline[0];
        assert_eq!(root.path, "index.md");
        assert_eq!(root.children[0].path, "letters.md");
        assert_eq!(
            root.children[0].children[0].path, "letters/first.md",
            "the whole spine, in the coordinates the sources are named by"
        );
    }

    /// A sidecar the plan admitted is a page of the site and publishes its
    /// payload beside it, with no other page embedding it: a PDF filed under
    /// a page, listed in the page's `contents:` and given an audience of its
    /// own. The payload is not shipped twice when a body reference reaches
    /// the same bytes.
    #[test]
    fn a_planned_sidecar_ships_its_payload_without_a_body_reference() {
        let fs = prov::InMemoryFs::default();
        for (path, text) in [
            (
                "index.md",
                "---\ntitle: Home\naudience: [family]\ncontents:\n- archive.md\n---\nHome.\n",
            ),
            (
                "archive.md",
                "---\ntitle: Archive\naudience: [family]\npart_of: index.md\ncontents:\n- attachments/scan.pdf.yaml\n---\nNothing here embeds the scan.\n",
            ),
            (
                "attachments/scan.pdf.yaml",
                "title: Scan\ncontent: scan.pdf\nattachment: true\naudience: [family]\npart_of: /archive.md\n",
            ),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        prov::block_on(fs.write_atomic(Path::new("/vault/attachments/scan.pdf"), b"%PDF-1.7"))
            .unwrap();
        let ws = Workspace::builder(fs).root("/vault").build();

        let admitted = ["index.md", "archive.md", "attachments/scan.pdf.yaml"];
        let site = try_collect(&ws, &admitted).unwrap();

        let page = site
            .sources
            .iter()
            .find(|s| s.source_rel_path == "attachments/scan.pdf.md")
            .expect("the sidecar is a page of the site, spelled as a source is");
        assert_eq!(page.dest_path, "attachments/scan.pdf.html");
        assert!(
            page.source_markdown.starts_with("---\n")
                && page.source_markdown.contains("content: scan.pdf"),
            "its metadata travels re-fenced, so the renderer knows the payload: {}",
            page.source_markdown
        );
        let scan: Vec<_> = site
            .attachments
            .iter()
            .filter(|a| a.dest_rel == "attachments/scan.pdf")
            .collect();
        assert_eq!(
            scan.len(),
            1,
            "the payload ships, once: {:?}",
            site.attachments
        );
        assert_eq!(scan[0].mime_type, "application/pdf");
        assert_eq!(scan[0].bytes.as_deref(), Some(&b"%PDF-1.7"[..]));
    }

    /// A manifest node the plan admitted is a page, and ships every file its
    /// manifest covers though no page embeds one. The rows travel in its
    /// collected copy in place of the manifest's path, rooted at the site, with
    /// what a row says about its file kept and its digest left behind.
    #[test]
    fn a_planned_manifest_node_ships_every_file_it_covers() {
        let fs = prov::InMemoryFs::default();
        for (path, text) in [
            (
                "index.md",
                "---\ntitle: Home\naudience: [family]\ncontents:\n- archive/photos.yaml\n---\nHome.\n",
            ),
            (
                "archive/photos.yaml",
                "title: Photos\nmanifest: photos.manifest.yaml\naudience: [family]\npart_of: /index.md\n",
            ),
            (
                "archive/photos.manifest.yaml",
                "title: Photos — manifest\nroot: photos/\nfiles:\n- path: 2019/lake.jpg\n  hash: sha256:00\n  title: The lake\n- path: scan.pdf\n",
            ),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        for (path, bytes) in [
            ("archive/photos/2019/lake.jpg", &b"JPG"[..]),
            ("archive/photos/scan.pdf", &b"%PDF-1.7"[..]),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), bytes)).unwrap();
        }
        let ws = Workspace::builder(fs).root("/vault").build();

        let site = try_collect(&ws, &["index.md", "archive/photos.yaml"]).unwrap();

        let mut shipped: Vec<_> = site
            .attachments
            .iter()
            .map(|a| a.dest_rel.as_str())
            .collect();
        shipped.sort();
        assert_eq!(
            shipped,
            ["archive/photos/2019/lake.jpg", "archive/photos/scan.pdf"]
        );
        let page = site
            .sources
            .iter()
            .find(|s| s.dest_path == "archive/photos.html")
            .expect("the node is a page of the site");
        let fm = &page.source_markdown;
        assert!(fm.contains("root: /archive/photos/"), "{fm}");
        assert!(fm.contains("path: 2019/lake.jpg"), "{fm}");
        assert!(fm.contains("title: The lake"), "{fm}");
        assert!(!fm.contains("hash:"), "{fm}");
        assert!(!fm.contains("photos.manifest.yaml"), "{fm}");
    }

    /// A held manifest's files are kept on another machine, and none of them
    /// ships, though every one is here. Its rows do, as one attachment beside
    /// its page; the page says who keeps them and shows the newest, and the
    /// keeper's address goes nowhere.
    #[test]
    fn a_held_manifest_node_ships_none_of_its_files() {
        let fs = prov::InMemoryFs::default();
        // Out of order, so the sample is seen to sort; one row unhashed and
        // one hashed otherwise, which the rows leave out; one in capitals.
        let mut manifest = String::from(
            "title: Photo — manifest\nroot: photo/\nheld:\n  by: Harris NAS\n  at: http://nas.example:8765/\nfiles:\n- path: 2019/lake.jpg\n  hash: sha256:AB\n",
        );
        for day in 1..=9 {
            manifest.push_str(&format!(
                "- path: 2020/{day:02}.jpg\n  hash: sha256:0{day}\n"
            ));
        }
        manifest.push_str("- path: 2021/unhashed.jpg\n- path: 2021/md5.jpg\n  hash: md5:ff\n");
        for (path, text) in [
            (
                "index.md",
                "---\ntitle: Home\naudience: [family]\ncontents:\n- photo.yaml\n---\nHome.\n",
            ),
            (
                "photo.yaml",
                "title: Photo\nmanifest: photo.manifest.yaml\naudience: [family]\npart_of: /index.md\n",
            ),
            ("photo.manifest.yaml", manifest.as_str()),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        prov::block_on(fs.write_atomic(Path::new("/vault/photo/2019/lake.jpg"), b"JPG")).unwrap();
        let ws = Workspace::builder(fs).root("/vault").build();

        let site = try_collect(&ws, &["index.md", "photo.yaml"]).unwrap();

        let [rows] = site.attachments.as_slice() else {
            panic!("only the rows ship: {:?}", site.attachments);
        };
        assert_eq!(rows.dest_rel, "photo.rows.json");
        assert_eq!(rows.mime_type, "application/json");
        let json = String::from_utf8(rows.bytes.clone().expect("generated, so carried")).unwrap();
        assert_eq!(
            json,
            concat!(
                r#"{"v":1,"by":"Harris NAS","count":10,"files":[["2019/lake.jpg","ab"],"#,
                r#"["2020/01.jpg","01"],["2020/02.jpg","02"],["2020/03.jpg","03"],"#,
                r#"["2020/04.jpg","04"],["2020/05.jpg","05"],["2020/06.jpg","06"],"#,
                r#"["2020/07.jpg","07"],["2020/08.jpg","08"],["2020/09.jpg","09"]]}"#,
            )
        );
        assert_eq!(rows.len, json.len() as u64);

        let page = site
            .sources
            .iter()
            .find(|s| s.dest_path == "photo.html")
            .expect("the node is a page of the site");
        let fm = &page.source_markdown;
        let meta = plates_render::frontmatter::parse_or_empty(fm)
            .unwrap()
            .frontmatter;
        let inlined = meta.get("manifest").unwrap();
        assert_eq!(
            inlined.get("held").unwrap().get("by").unwrap().as_str(),
            Some("Harris NAS")
        );
        assert_eq!(inlined.get("held").unwrap().get("at"), None, "{fm}");
        assert_eq!(inlined.get("count"), Some(&prov::Value::Int(10)), "{fm}");
        assert_eq!(
            inlined.get("rows").unwrap().as_str(),
            Some("/photo.rows.json")
        );
        assert_eq!(inlined.get("files"), None, "{fm}");
        let sample: Vec<(&str, &str)> = inlined
            .get("sample")
            .unwrap()
            .as_sequence()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row.get("path").unwrap().as_str().unwrap(),
                    row.get("sha256").unwrap().as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            sample,
            (2..=9)
                .rev()
                .map(|day| (format!("2020/{day:02}.jpg"), format!("0{day}")))
                .collect::<Vec<_>>()
                .iter()
                .map(|(p, h)| (p.as_str(), h.as_str()))
                .collect::<Vec<_>>()
        );
        for text in [fm.as_str(), json.as_str()] {
            assert!(!text.contains("nas.example"), "{text}");
            assert!(
                !text.contains("unhashed") && !text.contains("md5"),
                "{text}"
            );
        }
    }

    /// An album's source library: a manifest of three photographs that is on
    /// no site, and an album page picking two of them, the later one first.
    fn album_vault(held: bool) -> Workspace<prov::InMemoryFs> {
        let fs = prov::InMemoryFs::default();
        let hex = |c: char| c.to_string().repeat(64);
        let held = if held {
            "held:\n  by: Harris NAS\n  at: http://nas.example:8765/\n"
        } else {
            ""
        };
        let manifest = format!(
            "root: photo/\n{held}files:\n- path: 2019/lake.jpg\n  hash: sha256:{}\n- path: 2020/snow.jpg\n  hash: sha256:{}\n- path: 2021/private.jpg\n  hash: sha256:{}\n",
            hex('a'),
            hex('b'),
            hex('c')
        );
        let album = format!(
            "---\ntitle: Reunion\naudience: [public]\npart_of: /index.md\npicks_from: '[Photo](/photo.yaml)'\npicks:\n- sha256:{}\n- hash: sha256:{}\n  caption: Grandpa\n---\nThe 2019 reunion.\n",
            hex('b'),
            hex('a')
        );
        for (path, text) in [
            (
                "index.md",
                "---\ntitle: Home\naudience: [public]\ncontents:\n- photo.yaml\n- reunion.md\n---\nHome.\n",
            ),
            (
                "photo.yaml",
                "title: Photo\nmanifest: photo.manifest.yaml\npart_of: /index.md\n",
            ),
            ("photo.manifest.yaml", manifest.as_str()),
            ("reunion.md", album.as_str()),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        for file in ["2019/lake.jpg", "2020/snow.jpg", "2021/private.jpg"] {
            prov::block_on(fs.write_atomic(&Path::new("/vault/photo").join(file), b"JPG")).unwrap();
        }
        Workspace::builder(fs).root("/vault").build()
    }

    fn collected_frontmatter(site: &CollectedSite, dest: &str) -> (String, prov::meta::Mapping) {
        let page = site
            .sources
            .iter()
            .find(|s| s.dest_path == dest)
            .expect("the album is a page of the site");
        let fm = page.source_markdown.clone();
        let meta = plates_render::frontmatter::parse_or_empty(&fm)
            .unwrap()
            .frontmatter;
        (fm, meta)
    }

    /// **An album of a held archive publishes its picks, and only them.**
    /// Its rows list the two photographs it picks, in its order; the third,
    /// and the archive's node, never leave.
    #[test]
    fn an_album_of_a_held_archive_ships_its_picks_rows_alone() {
        let ws = album_vault(true);
        let site = try_collect(&ws, &["index.md", "reunion.md"]).unwrap();

        let [rows] = site.attachments.as_slice() else {
            panic!("only the album's rows ship: {:?}", site.attachments);
        };
        assert_eq!(rows.dest_rel, "reunion.rows.json");
        let json = String::from_utf8(rows.bytes.clone().unwrap()).unwrap();
        assert_eq!(
            json,
            format!(
                r#"{{"v":1,"by":"Harris NAS","count":2,"files":[["2020/snow.jpg","{}"],["2019/lake.jpg","{}"]]}}"#,
                "b".repeat(64),
                "a".repeat(64)
            )
        );

        let (fm, meta) = collected_frontmatter(&site, "reunion.html");
        let inlined = meta
            .get("manifest")
            .expect("the album stands as a manifest");
        assert_eq!(inlined.get("count"), Some(&prov::Value::Int(2)), "{fm}");
        assert_eq!(
            inlined.get("rows").unwrap().as_str(),
            Some("/reunion.rows.json")
        );
        let first = &inlined.get("sample").unwrap().as_sequence().unwrap()[0];
        assert_eq!(
            first.get("path").unwrap().as_str(),
            Some("2020/snow.jpg"),
            "the album's own first pick leads: {fm}"
        );
        assert!(fm.contains("The 2019 reunion."), "{fm}");
        for gone in [
            "picks",
            "photo.yaml",
            "private",
            &"c".repeat(64),
            "nas.example",
        ] {
            assert!(!fm.contains(gone) && !json.contains(gone), "{gone}: {fm}");
        }
    }

    /// **An album of an archive that is here ships the picked files**, at
    /// their own paths, as a manifest's do, and no other.
    #[test]
    fn an_album_of_a_present_archive_ships_its_picked_files() {
        let ws = album_vault(false);
        let site = try_collect(&ws, &["index.md", "reunion.md"]).unwrap();
        let mut shipped: Vec<&str> = site
            .attachments
            .iter()
            .map(|a| a.dest_rel.as_str())
            .collect();
        shipped.sort();
        assert_eq!(shipped, ["photo/2019/lake.jpg", "photo/2020/snow.jpg"]);
        let (fm, meta) = collected_frontmatter(&site, "reunion.html");
        let files = meta
            .get("manifest")
            .and_then(|m| m.get("files"))
            .and_then(|f| f.as_sequence())
            .expect("the picks are listed");
        assert_eq!(files.len(), 2, "{fm}");
        assert!(!fm.contains("private") && !fm.contains("picks"), "{fm}");
    }

    /// The rows are JSON however their paths are spelled, and a manifest
    /// with fewer rows than the sample shows all of them.
    #[test]
    fn held_rows_escape_their_strings() {
        use prov::prov_graph::manifest::ManifestEntry;
        let rows = vec![
            ManifestEntry {
                path: PathBuf::from("a\"b\\c/d\te.jpg"),
                hash: Some("sha256:Ff".into()),
                ..Default::default()
            },
            ManifestEntry {
                path: PathBuf::from("bad.jpg"),
                hash: Some("sha256:xyz".into()),
                ..Default::default()
            },
        ];
        let (bytes, count) = held_rows("Ann \"A\"", &rows);
        assert_eq!(count, 1);
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            r#"{"v":1,"by":"Ann \"A\"","count":1,"files":[["a\"b\\c/d\te.jpg","ff"]]}"#
        );
        assert_eq!(held_sample(&rows).len(), 1);
        assert_eq!(rows_dest("a/photo.html"), "a/photo.rows.json");
        assert_eq!(rows_dest("a/index.html"), "a/index.rows.json");
    }

    /// The other route to the same bytes — a page that embeds the payload —
    /// meets the sidecar's own claim in one attachment, not two.
    #[test]
    fn a_sidecar_and_a_body_reference_to_its_payload_ship_one_attachment() {
        let fs = prov::InMemoryFs::default();
        for (path, text) in [
            (
                "index.md",
                "---\ntitle: Home\naudience: [family]\ncontents:\n- attachments/scan.pdf.yaml\n---\nRead [the scan](attachments/scan.pdf).\n",
            ),
            (
                "attachments/scan.pdf.yaml",
                "title: Scan\ncontent: scan.pdf\nattachment: true\naudience: [family]\npart_of: /index.md\n",
            ),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        prov::block_on(fs.write_atomic(Path::new("/vault/attachments/scan.pdf"), b"%PDF-1.7"))
            .unwrap();
        let ws = Workspace::builder(fs).root("/vault").build();

        let site = try_collect(&ws, &["index.md", "attachments/scan.pdf.yaml"]).unwrap();
        let scans = site
            .attachments
            .iter()
            .filter(|a| a.dest_rel == "attachments/scan.pdf")
            .count();
        assert_eq!(scans, 1, "{:?}", site.attachments);
    }

    /// A page's reference to a file is judged the way its link to a page is.
    /// Three pictures embedded by one public page: one whose sidecar says
    /// `family` is withheld and named; one whose sidecar says nothing is
    /// carried by the page, as every attachment made before a sidecar could
    /// say is; one with no sidecar at all is carried too.
    #[test]
    fn a_file_whose_sidecar_names_another_audience_is_withheld() {
        let fs = prov::InMemoryFs::default();
        for (path, text) in [
            (
                "index.md",
                "---\ntitle: Home\naudience: [public]\ncontents:\n- attachments/private.jpg.yaml\n- attachments/quiet.jpg.yaml\n---\n![p](attachments/private.jpg) ![q](attachments/quiet.jpg) ![l](attachments/loose.jpg)\n",
            ),
            (
                "attachments/private.jpg.yaml",
                "title: Private\ncontent: private.jpg\nattachment: true\naudience: [family]\npart_of: /index.md\n",
            ),
            (
                "attachments/quiet.jpg.yaml",
                "title: Quiet\ncontent: quiet.jpg\nattachment: true\npart_of: /index.md\n",
            ),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        for name in ["private", "quiet", "loose"] {
            prov::block_on(fs.write_atomic(
                &Path::new("/vault/attachments").join(format!("{name}.jpg")),
                b"JPEG",
            ))
            .unwrap();
        }
        let ws = Workspace::builder(fs).root("/vault").build();

        // The public plan admits the page and neither sidecar.
        let site = try_collect(&ws, &["index.md"]).unwrap();
        let shipped: Vec<_> = site
            .attachments
            .iter()
            .map(|a| a.dest_rel.as_str())
            .collect();
        assert!(shipped.contains(&"attachments/quiet.jpg"), "{shipped:?}");
        assert!(shipped.contains(&"attachments/loose.jpg"), "{shipped:?}");
        assert!(
            !shipped.contains(&"attachments/private.jpg"),
            "a file that says who it is for stays home: {shipped:?}"
        );
        assert_eq!(site.withheld, vec!["attachments/private.jpg".to_string()]);

        // A plan that admits the sidecar ships the file, once.
        let site = try_collect(&ws, &["index.md", "attachments/private.jpg.yaml"]).unwrap();
        assert_eq!(
            site.attachments
                .iter()
                .filter(|a| a.dest_rel == "attachments/private.jpg")
                .count(),
            1,
            "{:?}",
            site.attachments
        );
        assert!(site.withheld.is_empty());
    }

    /// An album a page draws with `::album{src="…"}` is a document, and the
    /// attribute scan reading its `src` does not ship its record as a file:
    /// held back by the plan, it is withheld; admitted, it is a page.
    #[test]
    fn an_album_a_page_draws_is_never_shipped_as_a_file() {
        let fs = prov::InMemoryFs::default();
        for (path, text) in [
            (
                "index.md",
                "---\ntitle: Home\naudience: [public]\ncontents:\n- holiday.yaml\n---\nThe beach.\n\n::album{src=\"holiday.yaml\"}\n",
            ),
            (
                "holiday.yaml",
                "title: Holiday\nmanifest: holiday.manifest.yaml\naudience: [family]\npart_of: /index.md\n",
            ),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        let ws = Workspace::builder(fs).root("/vault").build();

        let site = try_collect(&ws, &["index.md"]).unwrap();
        assert!(
            site.attachments
                .iter()
                .all(|a| a.dest_rel != "holiday.yaml"),
            "{:?}",
            site.attachments
        );
        assert_eq!(site.withheld, vec!["holiday.yaml".to_string()]);
    }

    /// A cover is a picture the page shows, so it ships on an embed's terms
    /// with no body reference at all: carried by the book when its sidecar
    /// says nothing, withheld and named when its sidecar is for someone else.
    #[test]
    fn a_cover_ships_and_is_withheld_as_an_embed_is() {
        let fs = prov::InMemoryFs::default();
        for (path, text) in [
            (
                "index.md",
                "---\ntitle: Home\naudience: [public]\ncontents:\n- trip/trip.md\n- family/family.md\n---\n",
            ),
            (
                "trip/trip.md",
                "---\ntitle: Trip\naudience: [public]\npart_of: /index.md\ncover: '[Cover](view.jpg)'\ncontents:\n- view.jpg.yaml\n---\nNo picture in the text.\n",
            ),
            (
                "trip/view.jpg.yaml",
                "title: View\ncontent: view.jpg\nattachment: true\npart_of: /trip/trip.md\n",
            ),
            (
                "family/family.md",
                "---\ntitle: Family\naudience: [public]\npart_of: /index.md\ncover: portrait.jpg\ncontents:\n- portrait.jpg.yaml\n---\n",
            ),
            (
                "family/portrait.jpg.yaml",
                "title: Portrait\ncontent: portrait.jpg\nattachment: true\naudience: [family]\npart_of: /family/family.md\n",
            ),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        for payload in ["trip/view.jpg", "family/portrait.jpg"] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(payload), b"JPEG")).unwrap();
        }
        let ws = Workspace::builder(fs).root("/vault").build();

        let site = try_collect(&ws, &["index.md", "trip/trip.md", "family/family.md"]).unwrap();
        let shipped: Vec<_> = site
            .attachments
            .iter()
            .map(|a| a.dest_rel.as_str())
            .collect();
        assert!(shipped.contains(&"trip/view.jpg"), "{shipped:?}");
        assert!(
            !shipped.contains(&"family/portrait.jpg"),
            "a cover whose sidecar is for someone else stays home: {shipped:?}"
        );
        assert_eq!(site.withheld, vec!["family/portrait.jpg".to_string()]);
    }

    /// What a light device's memory knows: some files are not on this disk,
    /// and what each of them is. It recalls nothing, and writes down whatever
    /// it is asked to remember, so a test can say what was never remembered.
    #[derive(Default)]
    struct HeldElsewhere {
        held: HashMap<PathBuf, Elsewhere>,
        remembered: std::cell::RefCell<Vec<PathBuf>>,
    }

    impl HeldElsewhere {
        fn holding(rel: &str, hash: &str, len: u64) -> Self {
            Self {
                held: [(
                    PathBuf::from(rel),
                    Elsewhere {
                        hash: hash.to_string(),
                        len,
                    },
                )]
                .into_iter()
                .collect(),
                ..Self::default()
            }
        }
    }

    impl DigestMemo for HeldElsewhere {
        fn recall(&self, _rel: &Path, _len: u64, _mtime_ms: Option<i64>) -> Option<String> {
            None
        }
        fn remember(&self, rel: &Path, _len: u64, _mtime_ms: Option<i64>, _hash: &str) {
            self.remembered.borrow_mut().push(rel.to_path_buf());
        }
        fn elsewhere(&self, rel: &Path) -> Option<Elsewhere> {
            self.held.get(rel).cloned()
        }
    }

    /// Collect `admitted` with `digests` as the memory, digesting whatever is
    /// read as a string that says it was — so a hash that came from the disk
    /// cannot be mistaken for one that came from the memo.
    fn collect_remembering(
        ws: &Workspace<prov::InMemoryFs>,
        admitted: &[&str],
        digests: &dyn DigestMemo,
    ) -> CollectedSite {
        let docs: Vec<(PathBuf, bool)> = admitted
            .iter()
            .map(|p| (PathBuf::from(p), *p == "index.md"))
            .collect();
        prov::block_on(collect_documents(
            ws,
            &docs,
            Path::new(""),
            &CollectOptions {
                audience: "public",
                reach: &[],
                gate_field: "audience",
                strip_keys: &[],
                stamp: &NoStamp,
                id_by_path: &HashMap::new(),
                backlinks: &BTreeMap::new(),
                census: &[],
                spanning_root: None,
                digests,
                digest: |bytes| format!("read {} bytes", bytes.len()),
                id_links: &NoIdLinks,
                mount: "",
            },
        ))
        .unwrap()
    }

    /// The phone's case. A page embeds a photograph whose bytes were left in
    /// the cloud: nothing is on disk at `img/a.png`, and the memo knows what is
    /// there. The site ships it, described from the memo with no bytes, exactly
    /// as a recalled file is — and nothing is remembered, since there was no
    /// stat to remember it against.
    #[test]
    fn a_file_held_elsewhere_is_described_from_the_memo() {
        let ws = vault(&[("index.md", "---\ntitle: Home\n---\n![a](img/a.png)\n")]);
        let memo = HeldElsewhere::holding("img/a.png", "5e1f", 4096);

        let site = collect_remembering(&ws, &["index.md"], &memo);
        assert_eq!(site.attachments.len(), 1, "{:?}", site.attachments);
        let photo = &site.attachments[0];
        assert_eq!(photo.dest_rel, "img/a.png");
        assert_eq!(photo.source_path, PathBuf::from("img/a.png"));
        assert_eq!((photo.hash.as_str(), photo.len), ("5e1f", 4096));
        assert_eq!(photo.bytes, None);
        assert_eq!(photo.mime_type, "image/png");
        assert!(memo.remembered.borrow().is_empty());
    }

    /// The same absent file, and a memo with nothing to say about it: skipped,
    /// as every missing file always was.
    #[test]
    fn an_absent_file_the_memo_does_not_know_is_still_skipped() {
        let ws = vault(&[("index.md", "---\ntitle: Home\n---\n![a](img/a.png)\n")]);

        let site = collect_remembering(&ws, &["index.md"], &crate::digest::NoDigests);
        assert!(site.attachments.is_empty(), "{:?}", site.attachments);

        let memo = HeldElsewhere::holding("img/other.png", "5e1f", 4096);
        let site = collect_remembering(&ws, &["index.md"], &memo);
        assert!(site.attachments.is_empty(), "{:?}", site.attachments);
    }

    /// The disk wins. A file that is here is weighed from the disk, whatever
    /// the memo would say of it elsewhere — read, digested, remembered.
    #[test]
    fn a_file_on_disk_is_weighed_from_the_disk_whatever_the_memo_says() {
        let ws = vault(&[
            ("index.md", "---\ntitle: Home\n---\n![a](img/a.png)\n"),
            ("img/a.png", "PNG!"),
        ]);
        let memo = HeldElsewhere::holding("img/a.png", "5e1f", 4096);

        let site = collect_remembering(&ws, &["index.md"], &memo);
        assert_eq!(site.attachments.len(), 1, "{:?}", site.attachments);
        let photo = &site.attachments[0];
        assert_eq!((photo.hash.as_str(), photo.len), ("read 4 bytes", 4));
        assert_eq!(photo.bytes.as_deref(), Some(&b"PNG!"[..]));
        assert_eq!(*memo.remembered.borrow(), vec![PathBuf::from("img/a.png")]);
    }

    /// A sidecar the plan admits ships its payload by its own claim, with no
    /// page embedding it — and a payload held elsewhere ships on the same
    /// terms. The sidecar itself is a text file and always here; only the
    /// bytes it describes are away.
    #[test]
    fn a_planned_sidecar_ships_a_payload_held_elsewhere() {
        let ws = vault(&[
            (
                "index.md",
                "---\ntitle: Home\ncontents:\n- attachments/scan.pdf.yaml\n---\nHome.\n",
            ),
            (
                "attachments/scan.pdf.yaml",
                "title: Scan\ncontent: scan.pdf\nattachment: true\npart_of: /index.md\n",
            ),
        ]);
        let memo = HeldElsewhere::holding("attachments/scan.pdf", "9d0c", 812);

        let site = collect_remembering(&ws, &["index.md", "attachments/scan.pdf.yaml"], &memo);
        assert!(
            site.sources
                .iter()
                .any(|s| s.source_rel_path == "attachments/scan.pdf.md"),
            "the sidecar is still a page"
        );
        assert_eq!(site.attachments.len(), 1, "{:?}", site.attachments);
        let scan = &site.attachments[0];
        assert_eq!(scan.dest_rel, "attachments/scan.pdf");
        assert_eq!((scan.hash.as_str(), scan.len), ("9d0c", 812));
        assert_eq!(scan.bytes, None);
    }

    /// Being away does not get a file past its sidecar. One that says it is for
    /// another audience is withheld before anyone asks where its bytes are.
    #[test]
    fn a_file_held_elsewhere_is_still_withheld_by_its_sidecar() {
        let ws = vault(&[
            (
                "index.md",
                "---\ntitle: Home\naudience: [public]\n---\n![p](attachments/private.jpg)\n",
            ),
            (
                "attachments/private.jpg.yaml",
                "title: Private\ncontent: private.jpg\nattachment: true\naudience: [family]\n",
            ),
        ]);
        let memo = HeldElsewhere::holding("attachments/private.jpg", "77aa", 2048);

        let site = collect_remembering(&ws, &["index.md"], &memo);
        assert!(site.attachments.is_empty(), "{:?}", site.attachments);
        assert_eq!(site.withheld, vec!["attachments/private.jpg".to_string()]);
    }

    /// …and naming no root collects no outline, which leaves the render layer
    /// on the frontmatter fallback rather than on a tree nobody walked.
    #[test]
    fn no_spanning_root_collects_no_outline() {
        let ws = vault(&[("index.md", "---\ntitle: Home\n---\nHome.\n")]);
        let site = prov::block_on(collect_documents(
            &ws,
            &[(PathBuf::from("index.md"), true)],
            Path::new(""),
            &CollectOptions {
                audience: "public",
                reach: &[],
                gate_field: "audience",
                strip_keys: &[],
                stamp: &NoStamp,
                id_by_path: &HashMap::new(),
                backlinks: &BTreeMap::new(),
                census: &[],
                spanning_root: None,
                digests: &crate::digest::NoDigests,
                digest: |_| String::new(),
                id_links: &NoIdLinks,
                mount: "",
            },
        ))
        .unwrap();

        assert!(site.outline.is_empty());
    }

    /// An `id:` link in prose used to ship as a dead `href="id:…"`. With a
    /// registry to answer from it lands on the page the id names, in the
    /// coordinates the render resolves — site-root-absolute, rebased onto the
    /// anchor — with the locator and the wrapper kept.
    #[test]
    fn id_links_land_on_their_pages_in_site_coordinates() {
        let ws = vault(&[
            (
                "www/index.md",
                "---\ntitle: Home\n---\nSee [about](id:abc1234#why), [[id:abc1234|About]], \
                 ours [home](id:org/x2q521g), theirs [fig](id:fig/b9j9zgk), and \
                 [nobody](id:zzzzzzz).\n",
            ),
            ("www/about.md", "---\ntitle: About\n---\nAbout.\n"),
        ]);
        let id_by_path: HashMap<PathBuf, String> = [
            (PathBuf::from("www/about.md"), "abc1234".to_string()),
            (PathBuf::from("www/index.md"), "x2q521g".to_string()),
        ]
        .into_iter()
        .collect();
        let foreign: HashMap<(String, String), String> = [(
            ("fig".to_string(), "b9j9zgk".to_string()),
            "/fig/index.md".to_string(),
        )]
        .into_iter()
        .collect();
        let links = RegistryLinks::new("org", &id_by_path, Path::new("www"), "", &foreign);

        let site = prov::block_on(collect_documents(
            &ws,
            &[
                (PathBuf::from("www/index.md"), true),
                (PathBuf::from("www/about.md"), false),
            ],
            Path::new("www"),
            &CollectOptions {
                audience: "public",
                reach: &[],
                gate_field: "audience",
                strip_keys: &[],
                stamp: &NoStamp,
                id_by_path: &id_by_path,
                backlinks: &BTreeMap::new(),
                census: &[],
                spanning_root: None,
                digests: &crate::digest::NoDigests,
                digest: |_| String::new(),
                id_links: &links,
                mount: "",
            },
        ))
        .unwrap();

        let body = &site.sources[0].source_markdown;
        assert!(body.contains("[about](/about.md#why)"), "{body}");
        assert!(body.contains("[[/about.md|About]]"), "{body}");
        // Qualified with the reading workspace's own name is local.
        assert!(body.contains("[home](/index.md)"), "{body}");
        assert!(body.contains("[fig](/fig/index.md)"), "{body}");
        // Unanswerable: left as written.
        assert!(body.contains("[nobody](id:zzzzzzz)"), "{body}");
    }

    /// A page embedding and linking the card `trip/photo.jpg.yaml`, which
    /// declares `audience` when `audience` is given and nothing otherwise, and
    /// whose payload is `trip/photo.jpg`. The card's id is `abc1234`.
    fn trip(body: &str, audience: Option<&str>) -> Workspace<prov::InMemoryFs> {
        let fs = prov::InMemoryFs::default();
        let card = match audience {
            Some(a) => format!(
                "title: Photo\ncontent: photo.jpg\nattachment: true\naudience: [{a}]\npart_of: /trip.md\n"
            ),
            None => {
                "title: Photo\ncontent: photo.jpg\nattachment: true\npart_of: /trip.md\n".into()
            }
        };
        for (path, text) in [
            (
                "trip.md",
                format!(
                    "---\ntitle: Trip\naudience: [public]\ncontents:\n- trip/photo.jpg.yaml\n---\n{body}\n"
                ),
            ),
            ("trip/photo.jpg.yaml", card),
        ] {
            prov::block_on(fs.write_atomic(&Path::new("/vault").join(path), text.as_bytes()))
                .unwrap();
        }
        prov::block_on(fs.write_atomic(Path::new("/vault/trip/photo.jpg"), b"JPEG")).unwrap();
        Workspace::builder(fs).root("/vault").build()
    }

    /// Collect `admitted` out of a [`trip`] vault with the card's id in the
    /// registry, as a build with one does.
    fn collect_trip(ws: &Workspace<prov::InMemoryFs>, admitted: &[&str]) -> CollectedSite {
        let id_by_path: HashMap<PathBuf, String> = [
            (PathBuf::from("trip.md"), "x2q521g".to_string()),
            (PathBuf::from("trip/photo.jpg.yaml"), "abc1234".to_string()),
        ]
        .into_iter()
        .collect();
        let foreign = HashMap::new();
        let links = RegistryLinks::new("", &id_by_path, Path::new(""), "", &foreign);
        let docs: Vec<(PathBuf, bool)> = admitted
            .iter()
            .map(|p| (PathBuf::from(p), *p == "trip.md"))
            .collect();
        prov::block_on(collect_documents(
            ws,
            &docs,
            Path::new(""),
            &CollectOptions {
                audience: "public",
                reach: &[],
                gate_field: "audience",
                strip_keys: &[],
                stamp: &NoStamp,
                id_by_path: &id_by_path,
                backlinks: &BTreeMap::new(),
                census: &[],
                spanning_root: None,
                digests: &crate::digest::NoDigests,
                digest: |_| String::new(),
                id_links: &links,
                mount: "",
            },
        ))
        .unwrap()
    }

    fn shipped(site: &CollectedSite) -> Vec<&str> {
        site.attachments
            .iter()
            .map(|a| a.dest_rel.as_str())
            .collect()
    }

    /// An embed names the bytes a card stands for, not the card: by id or by
    /// path to the sidecar, the picture is drawn from the payload, and the
    /// payload ships — whether or not the card is a page of the site.
    #[test]
    fn an_embed_of_a_card_draws_its_payload() {
        let ws = trip("![by id](id:abc1234) ![by path](trip/photo.jpg.yaml)", None);
        for admitted in [&["trip.md"][..], &["trip.md", "trip/photo.jpg.yaml"][..]] {
            let site = collect_trip(&ws, admitted);
            let body = &site.sources[0].source_markdown;
            assert!(
                body.contains("![by id](trip/photo.jpg)"),
                "{admitted:?}: {body}"
            );
            assert!(
                body.contains("![by path](trip/photo.jpg)"),
                "{admitted:?}: {body}"
            );
            assert_eq!(shipped(&site), ["trip/photo.jpg"], "{admitted:?}");
            assert!(
                site.withheld.is_empty(),
                "{admitted:?}: {:?}",
                site.withheld
            );
        }
    }

    /// A link, unlike an embed, names the card: it lands on the card's page
    /// when the card is published, and on the payload when it is not.
    #[test]
    fn a_link_to_a_card_lands_on_its_page_or_else_its_payload() {
        let ws = trip("[the photo](id:abc1234)", None);

        let site = collect_trip(&ws, &["trip.md", "trip/photo.jpg.yaml"]);
        let body = &site.sources[0].source_markdown;
        assert!(body.contains("[the photo](/trip/photo.jpg.md)"), "{body}");

        let site = collect_trip(&ws, &["trip.md"]);
        let body = &site.sources[0].source_markdown;
        assert!(body.contains("[the photo](trip/photo.jpg)"), "{body}");
        assert_eq!(shipped(&site), ["trip/photo.jpg"]);
    }

    /// A payload reached through its card is gated as one reached by its own
    /// path: a card that names another audience keeps its bytes home.
    #[test]
    fn an_embed_of_a_card_for_another_audience_is_withheld() {
        let ws = trip("![by id](id:abc1234)", Some("family"));
        let site = collect_trip(&ws, &["trip.md"]);
        let body = &site.sources[0].source_markdown;
        assert!(body.contains("![by id](trip/photo.jpg)"), "{body}");
        assert!(shipped(&site).is_empty(), "{:?}", shipped(&site));
        assert_eq!(site.withheld, ["trip/photo.jpg"]);
    }

    /// Under a mount every coordinate carries the prefix, the mounted front
    /// page is not the site's, and a `serve_at:` claim is left at the site root.
    #[test]
    fn a_mount_prefixes_every_coordinate_but_a_serve_at_claim() {
        let ws = vault(&[
            (
                "README.md",
                "---\ntitle: fig\ncontents:\n- '[Site](/www/index.md)'\n---\n",
            ),
            (
                "www/index.md",
                "---\ntitle: fig\npart_of: '[fig](/README.md)'\ncontents:\n- '[Legal](/www/legal.md)'\n---\n![logo](logo.png)\n",
            ),
            (
                "www/legal.md",
                "---\ntitle: Legal\nserve_at: /privacy\npart_of: '[fig](/www/index.md)'\n---\nLegal.\n",
            ),
        ]);
        prov::block_on(
            ws.fs()
                .write_atomic(Path::new("/vault/www/logo.png"), b"\x89PNG"),
        )
        .unwrap();
        let census = prov::block_on(ws.census("README.md")).unwrap();
        let backlinks = prov::block_on(ws.backlinks("README.md")).unwrap();

        let site = prov::block_on(collect_documents(
            &ws,
            &[
                (PathBuf::from("www/index.md"), true),
                (PathBuf::from("www/legal.md"), false),
            ],
            Path::new("www"),
            &CollectOptions {
                audience: "public",
                reach: &[],
                gate_field: "audience",
                strip_keys: &[],
                stamp: &NoStamp,
                id_by_path: &HashMap::new(),
                backlinks: &backlinks,
                census: &census,
                spanning_root: Some(Path::new("README.md")),
                digests: &crate::digest::NoDigests,
                digest: |_| String::new(),
                id_links: &NoIdLinks,
                mount: "fig/",
            },
        ))
        .unwrap();

        let index = &site.sources[0];
        assert_eq!(index.source_rel_path, "fig/index.md");
        assert_eq!(index.dest_path, "fig/index.html");
        assert!(
            !index.is_index,
            "a mounted front page fronts the mount, not the site"
        );
        let legal = &site.sources[1];
        assert_eq!(legal.source_rel_path, "fig/legal.md");
        assert_eq!(
            legal.dest_path, "privacy.html",
            "serve_at is from the site root"
        );
        assert_eq!(
            legal
                .inbound
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            vec!["fig/index.md"]
        );
        assert_eq!(index.outbound[0].path, "fig/legal.md");
        assert_eq!(site.attachments[0].dest_rel, "fig/logo.png");
        assert_eq!(
            site.attachments[0].source_path,
            PathBuf::from("www/logo.png")
        );
        // The outline: README (outside the anchor, as written) → index → legal.
        let root = &site.outline[0];
        assert_eq!(root.path, "fig/README.md");
        assert_eq!(root.children[0].path, "fig/index.md");
        assert_eq!(root.children[0].children[0].path, "fig/legal.md");
    }

    // ── The audience's own page ──────────────────────────────────────────────

    /// A vault whose `audience` terms are documents: a family term node that
    /// carries no `audience:` of its own, a book tagged for family, and a
    /// private note.
    fn circle_vault(family: &str) -> (Workspace<prov::InMemoryFs>, prov::Discovered) {
        let fs = prov::InMemoryFs::default();
        let write = |path: &str, text: &str| {
            prov::block_on(fs.write_atomic(Path::new(path), text.as_bytes())).unwrap();
        };
        write(
            "/v/prov.yaml",
            "workspace_id: v\nroot: README.md\nid_storage: frontmatter\nfields:\n  audience:\n    values: closed\n    vocabulary: '[Audiences](/vocab/audiences.md)'\n",
        );
        write(
            "/v/README.md",
            "---\ntitle: Vault\nconfig: prov.yaml\ncontents:\n- '[Book](/book.md)'\n- '[Secret](/secret.md)'\n- '[Audiences](/vocab/audiences.md)'\n---\n",
        );
        write(
            "/v/vocab/audiences.md",
            "---\ntitle: Audiences\npart_of: '[Vault](/README.md)'\ncontents:\n- '[Family](/vocab/family.md)'\n---\n",
        );
        write("/v/vocab/family.md", family);
        write(
            "/v/book.md",
            "---\ntitle: Book\naudience: family\npart_of: '[Vault](/README.md)'\n---\nRead me.\n",
        );
        write(
            "/v/secret.md",
            "---\ntitle: Secret\npart_of: '[Vault](/README.md)'\n---\nNot for family.\n",
        );
        let prov::Discovery::Found(found) =
            prov::block_on(prov::discover(&fs, Path::new("/v"))).unwrap()
        else {
            panic!("the vault should be found");
        };
        let ws = Workspace::builder(fs).root("/v").workspace_id("v").build();
        (ws, found)
    }

    fn family_site(
        ws: &Workspace<prov::InMemoryFs>,
        found: &prov::Discovered,
    ) -> Result<(SitePlan, CollectedSite)> {
        let term = prov::block_on(crate::read_term_config(
            ws,
            &found.root_doc,
            &found.config,
            "audience",
            "family",
        ));
        let own_page = term.page.clone();
        let base = crate::SiteSpec {
            name: "family".into(),
            label: None,
            audience: "family".into(),
            gate_field: None,
            hold: Some("draft".into()),
            withhold: None,
            view: None,
            index: None,
            shell: None,
            stylesheet: None,
            style: None,
            lang: None,
            syntaxes: Vec::new(),
            header: None,
            footer: None,
        };
        let (spec, _) = base.with_term_config(term);
        let census = prov::block_on(ws.census(&found.root_doc)).unwrap();
        let plan = prov::block_on(crate::plan_site(
            ws,
            &spec,
            &[],
            &found.root_doc,
            &census,
            own_page.as_deref(),
        ))?;
        let backlinks = prov::block_on(ws.backlinks(&found.root_doc)).unwrap();
        let site = prov::block_on(collect_site(
            ws,
            &plan,
            &CollectOptions {
                audience: "family",
                reach: &[],
                gate_field: "audience",
                strip_keys: &[],
                stamp: &NoStamp,
                id_by_path: &HashMap::new(),
                backlinks: &backlinks,
                census: &census,
                spanning_root: Some(&found.root_doc),
                digests: &crate::digest::NoDigests,
                digest: |_| String::new(),
                id_links: &NoIdLinks,
                mount: "",
            },
        ))?;
        Ok((plan, site))
    }

    /// The circle's own page fronts its site though it names no audience —
    /// it is shared with the audience it describes by definition — from the
    /// archive's root, with the settings it carries for the site left home.
    #[test]
    fn a_circles_own_page_fronts_its_site_and_keeps_its_settings_home() {
        let (ws, found) = circle_vault(
            "---\ntitle: The Harris Family Archive\nterm: family\npart_of: '[Audiences](/vocab/audiences.md)'\ncolor: green\nsite:\n  stylesheet: family.css\n---\nWelcome, family.\n",
        );
        let (plan, site) = family_site(&ws, &found).expect("the site plans");

        assert_eq!(plan.index, Some(PathBuf::from("vocab/family.md")));
        assert_eq!(
            anchor_of(&plan),
            PathBuf::new(),
            "anchored at the archive's root"
        );

        let front = site
            .sources
            .iter()
            .find(|s| s.is_index)
            .expect("a front page");
        assert_eq!(front.dest_path, "index.html");
        assert!(front.source_markdown.contains("Welcome, family."));
        assert!(front.source_markdown.contains("color: green"));
        assert!(
            !front.source_markdown.contains("site:"),
            "{}",
            front.source_markdown
        );
        assert!(!front.source_markdown.contains("family.css"));

        let paths: Vec<&str> = site.sources.iter().map(|s| s.dest_path.as_str()).collect();
        assert!(paths.contains(&"book.html"), "{paths:?}");
        assert!(!paths.iter().any(|p| p.contains("secret")), "{paths:?}");
    }

    /// A style is carried, by name, from the circle's page to the theme, for
    /// the renderer to draw — and is not taken for a misspelled setting.
    #[test]
    fn a_circles_style_is_carried_to_its_theme() {
        let (ws, found) = circle_vault(
            "---\ntitle: Family\nterm: family\npart_of: '[Audiences](/vocab/audiences.md)'\nsite:\n  style: room\n---\nWelcome.\n",
        );
        let term = prov::block_on(crate::read_term_config(
            &ws,
            &found.root_doc,
            &found.config,
            "audience",
            "family",
        ));
        assert!(term.warnings.is_empty(), "{:?}", term.warnings);
        assert_eq!(term.style.as_deref(), Some("room"));
        let (spec, _) = crate::SiteSpec::from_export(&prov::exports::ExportSpec {
            name: "family".into(),
            label: None,
            gate: prov::exports::Gate {
                field: "audience".into(),
                value: "family".into(),
            },
            hold: None,
            withhold: None,
            view: None,
        })
        .with_term_config(term);
        assert_eq!(spec.style.as_deref(), Some("room"));
        let theme = prov::block_on(crate::read_theme(&ws, &spec, &[]));
        assert_eq!(theme.style.as_deref(), Some("room"));
        assert!(theme.template.is_none());
    }

    /// A circle that names a front page opens on it, and its own page — which
    /// nobody tagged — is not published at all.
    #[test]
    fn a_named_front_page_wins_over_the_circles_own_page() {
        let (ws, found) = circle_vault(
            "---\ntitle: Family\nterm: family\npart_of: '[Audiences](/vocab/audiences.md)'\nfront_page: '[Book](/book.md)'\n---\nNotes.\n",
        );
        let (plan, site) = family_site(&ws, &found).expect("the site plans");
        assert_eq!(plan.index, Some(PathBuf::from("book.md")));
        let paths: Vec<&str> = site
            .sources
            .iter()
            .map(|s| s.source_rel_path.as_str())
            .collect();
        assert!(!paths.iter().any(|p| p.contains("family")), "{paths:?}");
    }

    /// An own page the site's hold keeps back is a draft nobody chose to open
    /// on, so the site opens on a generated page rather than refusing.
    #[test]
    fn a_held_own_page_leaves_the_site_to_a_generated_front_page() {
        let (ws, found) = circle_vault(
            "---\ntitle: Family\nterm: family\ndraft: true\npart_of: '[Audiences](/vocab/audiences.md)'\n---\nNot yet.\n",
        );
        let (plan, site) = family_site(&ws, &found).expect("the site plans");
        assert_eq!(plan.index, None, "{plan:?}");
        assert!(!site.sources.iter().any(|s| s.is_index));
    }
}
