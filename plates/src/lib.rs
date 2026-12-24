//! Turning an archive into a website: where a vault's documents land, and what
//! ships alongside them.
//!
//! Two crates make a website out of a [`prov`] archive, and this is the outer
//! one. prov says *which documents* a site holds — the gate, the view, and the
//! one-way valve between them. [`plates_render`] says *what HTML a document
//! becomes*, reading nothing and resolving nothing. Between them sits the layer
//! this crate is: **where everything lands and what ships with it**.
//!
//! ```text
//!   prov            plates                   plates-render
//!   ─────           ──────                   ─────────────
//!   which           where it lands,          what it looks
//!   documents  ──▶  what ships with it  ──▶  like
//! ```
//!
//! # What that means concretely
//!
//! - **The anchor.** A site's front page's directory becomes the site's root,
//!   and every published coordinate is written relative to it. See
//!   [`collect::anchor_of`], and [`collect`]'s module docs for the one place two
//!   correct answers about a leading `/` have to be reconciled.
//! - **The reference scan.** Which files a page drags along: link targets,
//!   `src`/`href`/`srcset` attributes, and the frontmatter `attachments:`,
//!   `styles:` and `scripts:` lists. One scanner for Markdown, Djot and HTML,
//!   and what a body only *quotes* in code is not a reference.
//! - **Destinations.** Path-to-URL shaping, `serve_at:` claims, and refusing two
//!   documents that claim one address rather than letting one quietly overwrite
//!   the other.
//! - **The front page.** [`SitePlan`] on top of prov's export plan: an index
//!   resolved through the spanning relation so it survives renames, the rule
//!   that an index need not be among the entries but must be admitted by the
//!   gate, and [`IndexDirectory`] — a manifest node fronting a site with a whole
//!   covered directory, rebased onto the site root.
//! - **The link edges, both ways.** prov's census is about the *vault*, so a
//!   document the gate refused writes edges in it and is written about in it.
//!   Narrowing both directions to what a site may name is here, because this is
//!   the last layer that knows which documents were refused — and it is both
//!   ends of each edge, since a private target discloses as much as a private
//!   source. See [`SourceFile::inbound`] and [`SourceFile::outbound`]. The
//!   relation names travel with the edges and are never interpreted: a vault
//!   declares its own vocabulary.
//! - **The spanning outline.** Which document contains which, walked through the
//!   relation the *workspace configures* rather than through one dialect's
//!   `contents:`/`part_of:` spelling. It rides on
//!   [`CollectedSite::outline`](source::CollectedSite::outline) because reading a
//!   vault's `spanning:` needs a vault, and the renderer builds the site's
//!   navigation from it.
//! - **The theme.** Reading a declaration's shell and stylesheet into *text*,
//!   because the renderer cannot open a file.
//! - **The term node.** When a gate's field declares a reified vocabulary, its
//!   value is a document, and that document is where a site's front page and
//!   render settings are written. Reading them is [`term`] — no dialect of ours,
//!   only prov's `fields:`, prov's spanning relation and the two keys prov
//!   declines to interpret.
//! - **The link report.** Which of a site's links lead nowhere, told apart from
//!   the ones that lead somewhere this site does not publish — a render cannot
//!   tell those apart, and demotes both to the same unclickable span. See
//!   [`links`].
//! - **The mount.** A published page's foreign reference into a peer workspace
//!   mounts that peer's export for the same audience at `/<name>/`, planned and
//!   collected as the peer's own build would, every coordinate prefixed. See
//!   [`mount`], and [`collect::IdLinks`] for how a link crosses the boundary.
//!
//! # The dependency list is the design
//!
//! prov, `plates-render` and `thiserror`. That is the whole list, and it is
//! meant to stay that way: a site is planned and collected from a
//! [`prov::Workspace`] and nothing else, and `plates-render` is taken *without*
//! its `templating` feature, so no template engine is linked here — running the
//! render pipeline is the caller's job, not this crate's.
//!
//! What that buys is that a caller's several commands cannot drift. Building to
//! a directory, serving a live preview and uploading to a host are one collector
//! with different options bolted to it ([`collect::CollectOptions`]), rather
//! than three walks that agree until one of them is fixed.
//!
//! # What a caller still owns
//!
//! - **The config vocabulary.** Which block a vault declares its sites in is not
//!   read here, deliberately — that is a vault format's dialect, and a
//!   [`SiteSpec`] arrives already built. Two applications with different config
//!   formats can compose the same `SiteSpec` and get the same site. [`term`] is
//!   not an exception to this: it reads the archive's own `fields:`, which is
//!   prov's vocabulary rather than anyone's dialect, and a caller that wants
//!   none of it never calls it.
//! - **Spelling the gate field.** [`SiteSpec::gate_field`] names the field the
//!   gate is judged on, defaulting to [`plan::AUDIENCE_FIELD`]. Which field a
//!   vault's disclosure control lives in is a dialect like the rest, so the
//!   value arrives with the spec rather than being read here.
//! - **Running the renderer.** This crate hands back sources and attachments.
//!   Turning them into pages is `plates-render`'s, with the caller choosing when
//!   and where.

pub mod collect;
pub mod digest;
pub mod error;
pub mod links;
pub mod mount;
pub mod plan;
pub mod source;
pub mod spec;
pub mod term;
pub mod theme;

pub use collect::{
    CollectOptions, IdLinks, NoIdLinks, NoStamp, RegistryLinks, SourceStamp, anchor_of,
    collect_documents, collect_site, declared_dest, mime_type_from_ext, rebase, sanitize_component,
    sanitize_rel_path,
};
pub use digest::{DigestMemo, Elsewhere, NoDigests, mtime_ms};
pub use error::{Error, Result};
pub use links::{LinkDiagnostic, LinkProblem, link_diagnostics};
pub use mount::{MountOptions, MountReport, Mounted, collect_mounted};
pub use plan::{AUDIENCE_FIELD, plan_site, to_export};
pub use source::{Attachment, CollectedSite, SourceFile};
pub use spec::{
    FRONT_PAGE, IndexDirectory, SITE_ASSETS_DIR, SitePlan, SiteSpec, VisibleDoc, case_drift,
    finish, humanize,
};
// `text`/`text_list` stay behind the module path: they are settings-reading
// helpers a caller shares with this crate, not names the crate is about.
pub use term::{FRONT_PAGE_KEY, TERM_SITE_KEY, TERM_SITE_KEYS, TermConfig, read_term_config};
pub use theme::{DEFAULT_LANG, SiteTheme, arrangement_for, read_page_shells, read_theme};

/// Re-export both layers below, so a downstream caller names one `prov` and one
/// `plates_render` rather than tracking their versions separately.
pub use plates_render;
pub use prov;
