//! Site reconstruction and rendering.
//!
//! Rebuilds [`PublishedPage`]s from collected **sources** and renders the whole
//! site. The sources are already audience-scoped and visibility-filtered, but
//! pre-template — so the per-page pipeline here is: parse → template →
//! preprocess → render → transform_links → page assembly. Gated behind the
//! `templating` feature.
//!
//! Each source is parsed in its own grammar, which [`crate::body`] reads off the
//! path's extension. A site is not required to be all one format.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::frontmatter;
use indexmap::IndexMap;
use prov::ContentFormat;
use prov::Value as YamlValue;
use prov::views::{Reference, Row, Selection};
use serde_json::Value as JsonValue;

use crate::dates;

use crate::html::{HtmlRenderer, PageContext, SiteStyle};
use crate::nav::{build_site_nav_tree, forest_roots, nav_for_page, reading_order};
use crate::shell::{ShellExtension, ShellTemplate};
use crate::types::{
    DEFAULT_LANG, DateFields, Heading, LinkEdge, NavLink, OutlineNode, PageLayout, PublishedPage,
    SiteNavNode,
};
// Declared in `types` so that a caller that only *assembles* a header or footer
// — `plates::theme` — does not have to enable `templating` to name it.
pub use crate::types::FrameDoc;
use crate::{body, embed, links, page, template};

/// A stored source document to render.
pub struct SourceDoc {
    /// Canonical workspace-relative path including its extension, e.g.
    /// `"subdir/child.md"`. No leading slash. The extension is what decides the
    /// body's grammar, so it is load-bearing rather than decorative.
    pub path: String,
    /// The raw source: frontmatter, and the visibility-filtered, pre-template
    /// body.
    pub markdown: String,
    /// Whether this is the workspace root/index page (renders to `index.html`).
    pub is_root: bool,
    /// The documents that link *to* this one, each carrying the relation it is
    /// written in — `None` for a link written in prose.
    ///
    /// Supplied rather than derived, and not because it would be inconvenient:
    /// finding them means reading every document in the archive, and this crate
    /// reads nothing. The caller inverts the archive's links and hands over the
    /// answer in this render's coordinates.
    ///
    /// It is also where the disclosure lives. A path here becomes a titled link
    /// on the target's page, so a caller must pass **only sources this same
    /// site admits** — a document the gate held back must not be named by the
    /// page it happens to link to. A name this render does not recognize is
    /// dropped rather than published as a dead link, which makes the filter
    /// belt-and-braces rather than the whole guarantee; the guarantee is the
    /// caller's.
    ///
    /// A template reads this twice over: grouped by relation as `inbound`, and
    /// flattened to one entry per document as `backlinks`.
    ///
    /// Empty is the honest answer for a caller that computes none.
    pub inbound: Vec<LinkEdge>,
    /// The relation edges this document *writes*, on exactly
    /// [`inbound`](Self::inbound)'s terms — same coordinates, same obligation on
    /// the caller to have narrowed both ends to this site.
    ///
    /// Prose links out are absent by design rather than by omission: they carry
    /// no relation to group under, and the only key that publishes an unnamed
    /// link is the inbound `backlinks`. A template reads this as `relations`.
    pub outbound: Vec<LinkEdge>,
}

/// A fully rendered page: its output filename, HTML, and source identifier.
pub struct RenderedPage {
    /// Destination filename, e.g. `"index.html"` or `"subdir/child.html"`.
    pub dest_filename: String,
    /// The complete HTML document.
    pub html: String,
    /// The source document's identifier (frontmatter `id`), if it has one.
    pub id: Option<String>,
    /// Stylesheets the page links (frontmatter `styles`), as paths below the
    /// site root. The rendered HTML already points at them; **copying the files
    /// there is the caller's**, exactly as it is for `attachments`.
    pub styles: Vec<String>,
    /// Scripts the page loads (frontmatter `scripts`), on the same terms as
    /// [`styles`](Self::styles).
    pub scripts: Vec<String>,
}

pub use crate::types::{Arrangement, Expression, Grain, serve_at_dest};

/// Options controlling a site render.
#[derive(Clone)]
pub struct SiteOptions {
    /// Target audience (used for template `viewer_audience` variables).
    ///
    /// The *gate*, not the site's name: a site's public path segment is its own
    /// (`exports.<name>`), deliberately separate so an audience named to be
    /// precise about who is reading never becomes a URL. This field feeds the
    /// body templating only.
    pub audience: Option<String>,
    /// Site title override; defaults to the root page's title.
    pub site_title: Option<String>,
    /// Every file the site ships beside its pages — attachments, on the
    /// terms [`SourceDoc::path`] is spelled: site-relative, forward slashes.
    /// With it, a page's reference to a file the site does *not* ship is
    /// marked the way its link to a page the site does not publish is
    /// (`<span class="unpublished-link">`), instead of pointing at nothing:
    /// a picture whose sidecar says it is for someone else. `None` is a
    /// caller that cannot say, and leaves every file reference as written.
    pub published_files: Option<HashSet<String>>,
    /// Base URL for sitemap/canonical/feeds; when empty those are skipped.
    pub base_url: Option<String>,
    /// Generate SEO meta + sitemap/robots.
    pub generate_seo: bool,
    /// Generate Atom/RSS feeds + feed `<link>` tags. Both together, and only
    /// with a `base_url`: a feed needs absolute URLs, so without one there is
    /// no feed to advertise either.
    pub generate_feeds: bool,
    /// Caller-supplied appearance (theme/custom CSS/custom favicon).
    pub style: SiteStyle,
    /// How the site is arranged, from its declared view.
    pub arrangement: Arrangement,
    /// The archive's **spanning outline**, materialized by the caller: which
    /// document contains which, in declaration order, as a forest of
    /// [`OutlineNode`]s whose paths are spelled the way [`SourceDoc::path`] is.
    ///
    /// This is where a site's hierarchy comes from. A vault names the relation
    /// that contains (prov's `spanning:`), so re-deriving containment from
    /// `contents:`/`part_of:` here would hardcode one vault dialect's spelling
    /// of it and give every other vault the wrong nav. This crate reads no
    /// configuration, so the layer that holds the workspace walks the relation —
    /// `plates::collect_site` does it, and puts the result on
    /// `plates::CollectedSite::outline`.
    ///
    /// Empty falls the nav back to each page's own resolved
    /// `contents`/`part_of` links. Nodes naming documents this site does not
    /// publish are pruned; their published descendants hoist. See
    /// [`crate::nav`].
    pub outline: Vec<OutlineNode>,
    /// Which frontmatter fields hold a page's dates, as the workspace stamps
    /// them. The default reads the literal `created` and `updated`. See
    /// [`DateFields`].
    pub date_fields: DateFields,
    /// The site's shell template, as the text of the template file.
    ///
    /// A string rather than a path because this crate reads nothing: it is
    /// `wasm32-unknown-unknown`-portable, so a caller with a template on disk
    /// loads it and passes it in. `None` uses the built-in shell.
    ///
    /// The template is the whole document, `<!DOCTYPE html>` to `</html>`, with
    /// named slots for the parts a render computes. `{{name}}` inserts a text
    /// slot HTML-escaped; `{{{name}}}` inserts a raw HTML slot verbatim; each
    /// slot is one kind and writing it the other way is an error rather than a
    /// page full of `&lt;div&gt;`.
    ///
    /// | Slot | Kind | What it holds |
    /// |---|---|---|
    /// | `lang` | text | [`SiteOptions::lang`], for `<html lang="…">` |
    /// | `document_title` | text | `"Entry - Site"`, or the site's name on the front page |
    /// | `site_title` | text | the site's name on its own |
    /// | `body_class` | text | `has-site-nav`, or empty — write it inside `class="…"` |
    /// | `root_prefix` | text | `../` per level of depth, for a template's own link to `index.html` or `style.css` |
    /// | `head` | raw | stylesheet, favicon, SEO meta, feed links, the page's identity meta and its `styles:` |
    /// | `site_nav` | raw | the masthead and the navigation sidebar, empty when the site has no tree |
    /// | `breadcrumbs` | raw | the breadcrumb trail |
    /// | `toc` | raw | the page's outline ("On this page"), or empty |
    /// | `site_header` | raw | the site's [`header`](Self::header), rendered for this page |
    /// | `content` | raw | the rendered body, links already rewritten |
    /// | `pager` | raw | links to the previous and next page in reading order |
    /// | `site_footer` | raw | the site's [`footer`](Self::footer), rendered for this page |
    /// | `footer` | raw | the built-in attribution footer |
    /// | `scripts` | raw | the built-in interactivity script, then the page's `scripts:` |
    ///
    /// A [`shell_extension`](Self::shell_extension) adds slots of its own
    /// beside these.
    ///
    /// `<title>` is not part of `head`, so a template decides where its own
    /// title tag goes. A page whose frontmatter says `layout: bare` or
    /// `layout: verbatim` ignores the template entirely — both are statements
    /// that the page carries its own frame. See [`PageLayout`].
    ///
    /// A template that will not compile does not fail the render: the site is
    /// published in the built-in shell and the reason is reported on
    /// [`SiteRender::template_error`], because a broken theme should cost a
    /// site its styling rather than its publication.
    pub template: Option<String>,
    /// Shell templates a *page* may name, keyed by the vault-relative path it
    /// names them by — the text of each file, for the same reason
    /// [`template`](Self::template) is text.
    ///
    /// A page whose frontmatter says `shell: .config/sites/blog/poster.html` is
    /// wrapped in the entry under that key instead of the site's own shell. A
    /// key this map does not hold, or a template that will not compile, falls
    /// back to the site shell and is reported on
    /// [`SiteRender::page_shell_errors`] — the same bargain a broken site
    /// template gets, for the same reason. `bare` and `verbatim` pages take no
    /// shell at all, so a `shell:` on one of them is nothing to apply.
    pub templates: IndexMap<String, String>,
    /// BCP 47 language tag for every page's `<html lang="…">`. `"en"` unless
    /// the caller knows better; a vault written in another language should say
    /// so, since this is what a screen reader picks a voice from.
    pub lang: String,
    /// The caller is supplying `index.html` itself, so do not synthesize one.
    ///
    /// A site fronted by a manifest node (`plates::IndexDirectory`)
    /// serves an authored page copied verbatim, which never passes through this
    /// crate — so from here the render set simply has no root, which is
    /// otherwise precisely the signal that a front page must be generated.
    /// Without this flag the synthesized listing is written over the authored
    /// page, in the build directory and in the published namespace alike, and
    /// the site loses the front door it was fronted with.
    ///
    /// It does not make the nav, the feeds or the sitemap pretend a root exists.
    /// A supplied front page is outside this crate's knowledge — it contributes
    /// no title, no description, no nav entry and no sitemap row, exactly as a
    /// page nobody rendered should. An authored landing page carries its own
    /// `<title>` and meta tags; that is what fronting a site with one is for.
    pub front_page_supplied: bool,
    /// Grammars for highlighting code beyond the built-in set, keyed by the
    /// path the declaration named them by — the **text** of each
    /// `.sublime-syntax` file, for the reason [`template`](Self::template) is
    /// text.
    ///
    /// The built-in set is `two-face`'s 213 grammars, which is already most
    /// languages anyone fences a block in. This is for the rest: an in-house
    /// language, a config dialect, a notation a vault invented. A key here
    /// whose grammar declares `file_extensions: [wat]` is what makes
    /// ```` ```wat ```` colour.
    ///
    /// Assembled once for the whole site. A grammar that will not parse is
    /// reported on [`SiteRender::syntax_errors`] and skipped, never fatal —
    /// the bargain a broken shell template gets, for the same reason.
    ///
    /// Ignored entirely without the `syntax-highlighting` feature, where no
    /// block is coloured and there is nothing for a grammar to do.
    pub syntaxes: IndexMap<String, String>,
    /// The durable identifiers of the documents behind these pages, keyed by
    /// [`SourceDoc::path`] — each page's identifiers in the order they should
    /// be written.
    ///
    /// The hook an embedding publisher names a document by. A page's URL is not
    /// its identity: it moves when a site is re-anchored, re-arranged or
    /// mounted under a peer, so a reader's annotation layer — or a citation, or
    /// an index of what has been read — needs the *document's* name to key on.
    /// What this crate can say on its own is the page's frontmatter `id`, and it
    /// writes that unqualified when a page is absent here. What it cannot say is
    /// which archive that id belongs to, or what a publisher's own namespace
    /// calls the same document: reading a workspace's name needs a workspace,
    /// and a render has none — the same reason [`outline`](Self::outline) is
    /// supplied rather than derived.
    ///
    /// So the layer that holds the archive supplies them: a workspace-qualified
    /// `id:notes/1ch2991`, an `ark:/12345/…`, a DOI — most specific first. An
    /// entry **replaces** the plain `id:` default for that page rather than
    /// adding to it, because the two are the same document said twice; a caller
    /// that wants both writes both.
    ///
    /// See [`crate::page::generate_identity_meta`] for what is written.
    pub identifiers: HashMap<String, Vec<String>>,
    /// The site's header: a document rendered above every page's content,
    /// into the `site_header` shell slot. `None` writes an empty slot.
    ///
    /// A *document* — Markdown, Djot or HTML, read off its path's extension —
    /// rather than a shell partial, because a document already has everything
    /// a frame needs: the template vocabulary, so it can name the site, the
    /// page and the entries; `:vis`, so one footer can carry a line only one
    /// audience sees; and links that are rewritten like any body's, so
    /// `[About](/about.md)` works from a page at any depth. It is rendered
    /// **per page**, against that page's context, and its own metadata block
    /// is stripped and otherwise unread. It is not an entry: it never
    /// publishes as a page, never appears in the nav, and the caller that
    /// plans the site is expected to keep it out of the render set.
    ///
    /// The text, for the reason [`template`](Self::template) is text.
    pub header: Option<FrameDoc>,
    /// The site's footer, on exactly [`header`](Self::header)'s terms, into
    /// the `site_footer` slot. The built-in shell writes it before the
    /// attribution `footer` slot inside one `<footer>`.
    pub footer: Option<FrameDoc>,
    /// Slots the caller adds to its [`template`](Self::template) and to every
    /// shell a page names, filled per page. `None` is a site whose templates
    /// name only the built-in slots. See [`ShellExtension`].
    pub shell_extension: Option<Arc<dyn ShellExtension>>,
    /// The pages to draw, by [`SourceDoc::path`]. `None` draws every page.
    ///
    /// For a caller that kept the rest from an earlier render of the same
    /// site and knows which pages it changed. Every page is still read, so
    /// the ones drawn see the whole site in their nav, links and template
    /// context. The others come back in [`SiteRender::pages`] in their usual
    /// place with empty `html` and their bodies unrendered. A synthesized front
    /// page is drawn only when this is `None`, since it has no source to name,
    /// and no feed is written, since a feed holds every body.
    ///
    /// Drawing is most of a large site's render: each page's shell is filled
    /// against the whole nav, so re-drawing a site of thousands of pages to
    /// change one of them costs seconds.
    pub draw: Option<HashSet<String>>,
}

impl Default for SiteOptions {
    fn default() -> Self {
        Self {
            audience: None,
            site_title: None,
            published_files: None,
            base_url: None,
            generate_seo: true,
            generate_feeds: true,
            style: SiteStyle::default(),
            arrangement: Arrangement::default(),
            outline: Vec::new(),
            date_fields: DateFields::default(),
            template: None,
            templates: IndexMap::new(),
            lang: DEFAULT_LANG.to_string(),
            front_page_supplied: false,
            syntaxes: IndexMap::new(),
            identifiers: HashMap::new(),
            header: None,
            footer: None,
            shell_extension: None,
            draw: None,
        }
    }
}

/// The grammar set one render uses, and whether it had to be built.
///
/// The overwhelmingly common case is a site with no grammars of its own, which
/// should cost nothing: that arm borrows the process-wide bundle rather than
/// unpacking a second copy of a megabyte of dumps.
#[cfg(feature = "syntax-highlighting")]
enum ResolvedSyntaxes {
    Bundled,
    Custom(crate::syntax::Syntaxes),
}

#[cfg(feature = "syntax-highlighting")]
impl ResolvedSyntaxes {
    fn get(&self) -> &crate::syntax::Syntaxes {
        match self {
            Self::Bundled => crate::syntax::Syntaxes::bundled(),
            Self::Custom(set) => set,
        }
    }

    fn warnings(&self) -> &[String] {
        self.get().warnings()
    }
}

/// Assemble the grammars for one render — **once**, because unpacking the
/// dumps costs far more than using them and a site that did it per page would
/// pay that for every document it publishes.
#[cfg(feature = "syntax-highlighting")]
fn resolve_syntaxes(opts: &SiteOptions) -> ResolvedSyntaxes {
    if opts.syntaxes.is_empty() {
        return ResolvedSyntaxes::Bundled;
    }
    ResolvedSyntaxes::Custom(crate::syntax::Syntaxes::with_custom(
        opts.syntaxes
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str())),
    ))
}

/// The result of rendering a site: the pages plus the static/supplementary
/// assets (`style.css`, favicon, `sitemap.xml`, `robots.txt`, feeds).
pub struct SiteRender {
    /// Rendered pages.
    pub pages: Vec<RenderedPage>,
    /// `(filename, bytes)` assets to write alongside the pages.
    pub assets: Vec<(String, Vec<u8>)>,
    /// Why [`SiteOptions::template`] was ignored, when it was.
    ///
    /// A render has no error channel — every page in `pages` is real HTML — so a
    /// template that will not compile falls back to the built-in shell and says
    /// so here. A caller that can report it should: silently serving the wrong
    /// design is how a broken theme survives a release.
    pub template_error: Option<String>,
    /// Why a page's own `shell:` was ignored, once per shell rather than once
    /// per page that named it.
    ///
    /// Separate from [`template_error`](Self::template_error) because the two
    /// are different failures with different fixes: that one is the site's
    /// shell, this one is a page naming a template the site does not carry or
    /// cannot compile. Both fall back to a shell that works, and both are the
    /// caller's to report.
    pub page_shell_errors: Vec<String>,
    /// Why a grammar in [`SiteOptions::syntaxes`] was ignored, once per
    /// grammar.
    ///
    /// A `.sublime-syntax` that will not parse costs the languages it covered
    /// their colour and nothing else — every other block still highlights, and
    /// the site still publishes. Empty without the `syntax-highlighting`
    /// feature, where no grammar is consulted in the first place.
    pub syntax_errors: Vec<String>,
    /// What went wrong in a page's **body** template, named by the page.
    ///
    /// A body whose template will not expand publishes its own source, and says
    /// so here, as [`template_error`](Self::template_error) and
    /// [`page_shell_errors`](Self::page_shell_errors) do for a *shell*. It
    /// carries warnings that are not failures too: a `{{ }}` outside a link
    /// destination or a directive's attributes is not a template, and the page
    /// publishes it as the text it is.
    pub body_template_errors: Vec<String>,
}

/// Reconstruct [`PublishedPage`]s from stored sources, fully rendering each
/// page's `rendered_body` (template → preprocess → twig → link rewrite).
///
/// The returned set does **not** include a synthesized index; that is
/// [`synthesize_index`]'s job, applied by [`render_site`] when no source claims
/// `is_root`.
///
/// The returned set also drops whatever the body templates had to say. A
/// caller that wants those calls [`render_site`], which carries them in
/// [`SiteRender::body_template_errors`]; this entry point has no error channel
/// and adding one to its return type would change what a page *is*.
pub fn build_pages(sources: &[SourceDoc], opts: &SiteOptions) -> Vec<PublishedPage> {
    #[cfg(feature = "syntax-highlighting")]
    let syntaxes = resolve_syntaxes(opts);
    let (mut pages, prepared) = prepare(sources, opts);
    // No front page is synthesized here, so the reading order is the forest's
    // own; `render_site` hangs it under the index first.
    let order = ReadingOrder::new(&build_site_nav_tree(&pages, &opts.outline));
    let bodies = Bodies {
        pages: &pages,
        opts,
        prepared: &prepared,
        order: &order,
        #[cfg(feature = "syntax-highlighting")]
        syntaxes: syntaxes.get(),
    };
    let drawn = each_index(pages.len(), |i| bodies.draw(i));
    for (page, body) in pages.iter_mut().zip(drawn) {
        body.fill(page);
    }
    pages
}

/// Everything a render has in hand before the first body is rendered.
///
/// Two phases rather than one, because a body's template can name what the
/// site *is* — the entries, the page after this one — and the site is not
/// known until every source's metadata has been read. So the metadata is read
/// first, into a [`PublishedPage`] with an empty body, and the bodies are
/// rendered against the whole.
struct Prepared {
    /// Sanitized source path → destination, for link rewriting and for
    /// resolving a `contents:`/`part_of:` entry.
    path_to_filename: HashMap<PathBuf, String>,
    /// The template context's site-level half and per-path lookups.
    collected: Collected,
    /// Each source's metadata block and body, parsed once; parallel to the
    /// sources.
    parsed: Vec<frontmatter::ParsedFile>,
    /// Sanitized source path → its index in the sources, for drawing a node
    /// a page names in place ([`embed`]).
    by_path: HashMap<PathBuf, usize>,
}

/// Read every source's metadata into a page with no body yet, and assemble
/// what the bodies will be rendered against.
fn prepare(sources: &[SourceDoc], opts: &SiteOptions) -> (Vec<PublishedPage>, Prepared) {
    // Map sanitized canonical `.md` path → output `.html` filename (root →
    // index.html, a `serve_at:` claim to what it claims). Sources are keyed by
    // their workspace-relative path; we sanitize keys so that frontmatter links
    // (which may carry unsanitized characters) resolve against them.
    //
    // …and, from the same parse, the frontmatter title (for contents/parent
    // titles). One pass because both answers come out of one metadata block,
    // and parsing the corpus twice to ask it two questions is a parse per
    // document nobody needs.
    //
    // …and the resolver a `contents:`/`part_of:` entry is read through, fed
    // from the same block: the `id` a page carries and the names it answers
    // to. See [`Resolver`].
    let mut path_to_filename: HashMap<PathBuf, String> = HashMap::new();
    let mut title_map: HashMap<PathBuf, String> = HashMap::new();
    let mut resolver = Resolver::new();
    let mut parsed = Vec::with_capacity(sources.len());
    let mut by_path = HashMap::with_capacity(sources.len());
    for (i, s) in sources.iter().enumerate() {
        let key = PathBuf::from(links::sanitize_rel_path(&s.path));
        by_path.insert(key.clone(), i);
        let file = frontmatter::parse_or_empty(&s.markdown).unwrap_or(frontmatter::ParsedFile {
            frontmatter: IndexMap::new(),
            body: s.markdown.clone(),
        });
        if let Some(t) = frontmatter::get_string(&file.frontmatter, "title") {
            title_map.insert(key.clone(), t.to_string());
        }
        resolver.learn(&key, &file.frontmatter);
        path_to_filename.insert(key, dest_for(&s.path, s.is_root, &file.frontmatter));
        parsed.push(file);
    }

    // The collection context, from the same sources and therefore from the
    // same gate: `build_pages` is handed the audience-admitted set, so a
    // template cannot name a withheld document because the data holding it was
    // never assembled. That is a property of *where* this is built, which is
    // why `a_template_cannot_reach_a_withheld_document` tests the shape of the
    // pipeline rather than a check inside it.
    let collected = collect_context(sources, &parsed, opts, &path_to_filename, &resolver);

    let pages = sources
        .iter()
        .zip(&parsed)
        .map(|(s, file)| page_skeleton(s, file, opts, &path_to_filename, &title_map, &resolver))
        .collect();

    (
        pages,
        Prepared {
            path_to_filename,
            collected,
            parsed,
            by_path,
        },
    )
}

/// What every body of a site is rendered against.
struct Bodies<'a> {
    /// The source pages, parallel to [`Prepared::parsed`]: the front page
    /// [`render_site`] synthesizes is not among them, since it has no source
    /// and its body is already HTML.
    pages: &'a [PublishedPage],
    opts: &'a SiteOptions,
    prepared: &'a Prepared,
    /// The nav's reading order, where a page's neighbours come from.
    order: &'a ReadingOrder,
    #[cfg(feature = "syntax-highlighting")]
    syntaxes: &'a crate::syntax::Syntaxes,
}

/// One page's body, drawn.
#[derive(Default)]
struct DrawnBody {
    html: String,
    markdown: String,
    headings: Vec<Heading>,
    /// The page's own half of the template context, with `headings` and its
    /// neighbours in it: what the site's header and footer are rendered
    /// against.
    values: serde_json::Map<String, JsonValue>,
    /// What the body's template had to say, for
    /// [`SiteRender::body_template_errors`].
    reports: Vec<String>,
}

impl DrawnBody {
    /// Put the body in its page, and give back what is not the page's.
    fn fill(self, page: &mut PublishedPage) -> (serde_json::Map<String, JsonValue>, Vec<String>) {
        page.rendered_body = self.html;
        page.markdown_body = self.markdown;
        page.headings = self.headings;
        (self.values, self.reports)
    }
}

/// The nav's [`reading_order`], and where each page stands in it.
struct ReadingOrder {
    links: Vec<NavLink>,
    at: HashMap<String, usize>,
}

impl ReadingOrder {
    fn new(tree: &[SiteNavNode]) -> Self {
        let links = reading_order(tree);
        let at = links
            .iter()
            .enumerate()
            .map(|(i, link)| (link.href.clone(), i))
            .collect();
        Self { links, at }
    }

    /// The page before and after `dest`, as [`neighbours`](crate::nav::neighbours)
    /// answers it, without walking the order for every page.
    fn neighbours(&self, dest: &str) -> (Option<&NavLink>, Option<&NavLink>) {
        let Some(&at) = self.at.get(dest) else {
            return (None, None);
        };
        (
            at.checked_sub(1).and_then(|i| self.links.get(i)),
            self.links.get(at + 1),
        )
    }
}

/// `work` done for each index below `n`, the answers in order: on every core
/// where the `parallel` feature asks for it and there are threads to use.
fn each_index<R: Send>(n: usize, work: impl Fn(usize) -> R + Sync + Send) -> Vec<R> {
    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    {
        use rayon::prelude::*;
        (0..n).into_par_iter().map(work).collect()
    }
    #[cfg(not(all(feature = "parallel", not(target_family = "wasm"))))]
    {
        (0..n).map(work).collect()
    }
}

// ── The template context ────────────────────────────────────────────────────

/// The site-level context, plus the two per-path lookups a page's own half of
/// it is assembled from.
struct Collected {
    /// `site`, `entries` and `groups` — one copy for the whole render, borrowed
    /// by every page rather than cloned into each.
    context: template::SiteContext,
    /// The entry record for each source, keyed by its sanitized path. This is
    /// what a page names as `page`, and what a breadcrumb trail is made of.
    by_path: HashMap<PathBuf, JsonValue>,
    /// The same records keyed by the href each publishes at — the coordinate a
    /// resolved `contents:`/`part_of:` link carries, so `children` and
    /// `parent` can be entries without a walk over every record per child.
    by_href: HashMap<String, PathBuf>,
    /// Each source's container, for walking a trail back to the root.
    parent_of: HashMap<PathBuf, PathBuf>,
    /// Each source's contained pages, when the caller supplied the archive's
    /// [outline](SiteOptions::outline): the spine the *vault* declares, pruned
    /// to what this site publishes by [`crate::nav::pruned_edges`] — the same edges the
    /// nav tree is built from.
    ///
    /// `None` is the fallback, where a page's own `contents:`/`part_of:` is the
    /// only answer available.
    spine: Option<HashMap<PathBuf, Vec<PathBuf>>>,
    /// The entry records of the documents linking *to* each source, keyed the
    /// same way. Resolved against `by_path`, so a name no page in this render
    /// answers to is already gone.
    ///
    /// The flat union — a typed relation and a sentence of prose are one
    /// inbound reference here — which is what `backlinks` has always meant and
    /// goes on meaning.
    backlinks: HashMap<PathBuf, Vec<JsonValue>>,
    /// The same inbound edges filed under the relation that carries each one:
    /// per source, a mapping of relation name to entry records. Prose links are
    /// absent, having no name to file under.
    inbound: HashMap<PathBuf, JsonValue>,
    /// The relation edges each source *writes*, filed the same way.
    relations: HashMap<PathBuf, JsonValue>,
    /// Entry records in the site's order, so a breadcrumb walk and `entries`
    /// agree about what an entry is.
    order: Vec<PathBuf>,
}

/// Assemble everything a template can name, from frontmatter alone.
///
/// Frontmatter alone is the point: an entry record needs a title, a href, a
/// date and its group keys, and every one of those is metadata. Nothing here
/// renders a body, so the context is available *before* the first page is
/// built — which is what breaks the circularity of a page whose template lists
/// the pages.
fn collect_context(
    sources: &[SourceDoc],
    parsed: &[frontmatter::ParsedFile],
    opts: &SiteOptions,
    path_to_filename: &HashMap<PathBuf, String>,
    resolver: &Resolver,
) -> Collected {
    let mut by_path: HashMap<PathBuf, JsonValue> = HashMap::new();
    let mut parent_of: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut sortable: Vec<(i32, PathBuf)> = Vec::new();
    let mut root_title: Option<String> = None;
    // Kept whole rather than reduced to group keys here, because prov's grouper
    // takes metadata and answers the grouping question itself — see
    // [`groups_of`].
    let mut meta_of: HashMap<PathBuf, YamlValue> = HashMap::new();

    for (idx, (s, file)) in sources.iter().zip(parsed).enumerate() {
        let key = PathBuf::from(links::sanitize_rel_path(&s.path));
        let fm = &file.frontmatter;

        let title = frontmatter::get_string(fm, "title")
            .map(String::from)
            .unwrap_or_else(|| filename_to_title(&s.path));
        if s.is_root {
            root_title = Some(title.clone());
        }

        let date = frontmatter::get_string(fm, "date_of_document")
            .or_else(|| opts.date_fields.created_in(fm))
            .or_else(|| opts.date_fields.updated_in(fm))
            .filter(|d| !d.is_empty())
            .map(String::from);
        let meta = YamlValue::Mapping(fm.clone());
        let group_keys = group_labels(
            opts.arrangement.keys_of(Path::new(&s.path), &meta),
            Path::new(&s.path),
            resolver,
        );

        // …unless the caller walked the archive's own spanning relation, which
        // is a better answer to the same question and is applied below.
        if opts.outline.is_empty()
            && let Some(parent) = frontmatter::get_string(fm, "part_of")
            && let Some(parent) = resolver.key(Path::new(&s.path), parent)
        {
            parent_of.insert(key.clone(), parent);
        }

        let href = path_to_filename
            .get(&key)
            .cloned()
            .unwrap_or_else(|| dest_for(&s.path, s.is_root, fm));

        by_path.insert(
            key.clone(),
            entry_value(&s.path, &title, &href, date, fm, group_keys, s.is_root),
        );
        meta_of.insert(key.clone(), meta);

        // Source order, `nav_order` overriding — the rule `crate::nav` sorts
        // siblings by, restated here so a template listing entries and a nav
        // listing them cannot disagree.
        let order_key = fm
            .get("nav_order")
            .and_then(|v| match v {
                YamlValue::Int(i) => Some(*i as i32),
                YamlValue::Float(f) => Some(*f as i32),
                YamlValue::String(st) => st.parse::<i32>().ok(),
                _ => None,
            })
            .unwrap_or(idx as i32);
        sortable.push((order_key, key));
    }

    // The archive's spine, in place of the `part_of` read above. A vault *names*
    // the relation that contains (prov's `spanning:`), so a context assembled
    // from one dialect's spelling of it would give a template a `parent` and a
    // trail that contradict the nav rendered beside them. Pruned by `nav`, from
    // the same edges the nav tree is built out of.
    let spine = (!opts.outline.is_empty()).then(|| {
        let mut spine: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        for edge in
            crate::nav::pruned_edges(&opts.outline, &|path| by_path.contains_key(Path::new(path)))
        {
            let (container, contained) =
                (PathBuf::from(edge.container), PathBuf::from(edge.contained));
            spine
                .entry(container.clone())
                .or_default()
                .push(contained.clone());
            parent_of.entry(contained).or_insert(container);
        }
        spine
    });

    sortable.sort_by_key(|(k, _)| *k);
    let order: Vec<PathBuf> = sortable.into_iter().map(|(_, key)| key).collect();
    let entries: Vec<JsonValue> = order
        .iter()
        .filter_map(|key| by_path.get(key).cloned())
        .collect();

    // After the loop, because a linked document is an *entry* and the entries do
    // not all exist until the loop has run — a document is routinely linked to
    // by one that comes after it.
    let mut backlinks = HashMap::new();
    let mut inbound = HashMap::new();
    let mut relations = HashMap::new();
    for s in sources {
        let key = PathBuf::from(links::sanitize_rel_path(&s.path));
        backlinks.insert(
            key.clone(),
            entry_records(s.inbound.iter().map(|e| e.path.as_str()), &by_path),
        );
        inbound.insert(key.clone(), edges_by_relation(&s.inbound, &by_path));
        relations.insert(key, edges_by_relation(&s.outbound, &by_path));
    }

    let site = serde_json::json!({
        "title": opts
            .site_title
            .clone()
            .or(root_title)
            .unwrap_or_else(|| DEFAULT_SITE_TITLE.to_string()),
        "lang": opts.lang.clone(),
        "base_url": opts.base_url.clone().unwrap_or_default(),
    });

    let by_href = by_path
        .iter()
        .filter_map(|(path, entry)| Some((entry.get("href")?.as_str()?.to_string(), path.clone())))
        .collect();

    Collected {
        context: template::SiteContext::new(
            site,
            entries,
            groups_of(&order, &meta_of, &by_path, &opts.arrangement, resolver),
        ),
        by_path,
        by_href,
        parent_of,
        spine,
        order,
        backlinks,
        inbound,
        relations,
    }
}

/// The entry records a set of linked paths names.
///
/// Sorted by path and deduplicated here rather than trusted from the caller,
/// because a rendered page is a build artifact and two builds of one archive
/// have to be the same bytes. The caller counts *link sites* — a document
/// linking here from both its frontmatter and its prose is two backlinks — and
/// a reader wants the document once.
///
/// A name `by_path` does not answer to is dropped, on the rule
/// `resolve_link` already follows for a `contents:` entry: a link this render
/// cannot address is a 404 waiting to be published.
fn entry_records<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    by_path: &HashMap<PathBuf, JsonValue>,
) -> Vec<JsonValue> {
    let mut keys: Vec<PathBuf> = paths
        .into_iter()
        .map(|path| PathBuf::from(links::sanitize_rel_path(path)))
        .collect();
    keys.sort();
    keys.dedup();
    keys.iter()
        .filter_map(|key| by_path.get(key).cloned())
        .collect()
}

/// Edges filed under the relation each is written in: a mapping of name to
/// entry records, which is what makes `inbound.sequel.0.title` an address.
///
/// **The names are the vault's.** Whatever relations the archive declares are
/// the keys, and no vocabulary is assumed — including the relation the site's
/// own navigation is built from, which appears here like any other because it
/// is one.
///
/// An unnamed edge — a link written in prose — is dropped rather than gathered
/// under a reserved key: `body` is a name a vault may legitimately give a
/// relation, and the flat `backlinks` already carries those links.
///
/// A relation whose every target this render cannot answer for produces **no
/// key at all**, rather than an empty list. The list would render as nothing
/// either way; the key would still be a statement that the edge exists, which is
/// the one thing a filtered edge must not say.
fn edges_by_relation(edges: &[LinkEdge], by_path: &HashMap<PathBuf, JsonValue>) -> JsonValue {
    let mut by_relation: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for edge in edges {
        let Some(relation) = edge.relation.as_deref() else {
            continue;
        };
        by_relation
            .entry(relation)
            .or_default()
            .push(edge.path.as_str());
    }
    let mut out = serde_json::Map::new();
    for (relation, paths) in by_relation {
        let records = entry_records(paths, by_path);
        if !records.is_empty() {
            out.insert(relation.to_string(), JsonValue::Array(records));
        }
    }
    JsonValue::Object(out)
}

/// One entry, as a template names it.
///
/// `date_year` and `date_month` are here rather than in a filter syntax on
/// purpose: a filter language is the thing that turns a template format into a
/// template *engine*, and this crate already knows how to read a date. A field
/// that turns out to be wanted is one line; a filter grammar is permanent.
///
/// `color` is such a line. It is the word a document names its colour with —
/// `color: green` — read as written, so a listing can dress each entry in the
/// tone its author chose (`class="cover tone-{{book.color}}"`); which tones
/// exist and what they look like is the stylesheet's to say.
fn entry_value(
    path: &str,
    title: &str,
    href: &str,
    date: Option<String>,
    fm: &IndexMap<String, YamlValue>,
    group_keys: Vec<String>,
    is_root: bool,
) -> JsonValue {
    let normalized = date.as_deref().and_then(dates::to_rfc3339);
    serde_json::json!({
        "path": path,
        "title": title,
        "href": href,
        "date": date,
        "date_year": normalized.as_deref().and_then(|d| d.get(0..4)),
        "date_month": normalized.as_deref().and_then(|d| d.get(0..7)),
        "id": frontmatter::get_string(fm, "id"),
        "description": frontmatter::get_string(fm, "description"),
        "color": frontmatter::get_string(fm, "color"),
        "group_keys": group_keys,
        "is_root": is_root,
    })
}

/// Gather entries into `{key, entries}` records, ascending by group key.
///
/// The buckets and their order are prov's, not this crate's: a published site
/// and the picker over the archive it came from must file a letter about two
/// people under both their names, and in the same order, or the site reads
/// differently from the vault. The grouper is pure, so it costs this crate none
/// of its portability.
///
/// Empty when the arrangement is containment, because then nothing is grouped —
/// which is also the honest answer for `:::group` on an ungrouped site: no
/// groups, so no repetitions.
///
/// prov's `ungrouped` bucket is deliberately dropped rather than appended as a
/// group of its own: an entry no field gave a key for belongs under no heading,
/// and `entries` already lists every one of them for a template that wants the
/// flat set. The synthesized index keeps its own labelled bucket
/// ([`group_entries`]), which is a *nav* question and answered there.
fn groups_of(
    order: &[PathBuf],
    meta_of: &HashMap<PathBuf, YamlValue>,
    by_path: &HashMap<PathBuf, JsonValue>,
    arrangement: &Arrangement,
    resolver: &Resolver,
) -> Vec<JsonValue> {
    let Arrangement::Grouped(key) = arrangement else {
        return Vec::new();
    };
    // The view name is prov's handle for the selection and nothing here reads
    // it back; the arrangement arrives without one.
    let selection = Selection {
        view: String::new(),
        rows: order
            .iter()
            .filter_map(|path| {
                let meta = meta_of.get(path)?;
                // A key that is a link to a source of this render is a
                // reference, so prov groups it by the source it names and
                // labels the group by its title rather than by the spelling.
                let references = arrangement
                    .keys_of(path, meta)
                    .iter()
                    .filter_map(|key| resolver.reference(path, key))
                    .collect();
                Some(Row {
                    path: path.clone(),
                    id: None,
                    ancestors: Vec::new(),
                    meta: meta.clone(),
                    references,
                })
            })
            .collect(),
        failures: Vec::new(),
    };
    prov::views::group(&selection, key)
        .groups
        .into_iter()
        .map(|group| {
            let entries: Vec<JsonValue> = group
                .rows
                .iter()
                .filter_map(|row| by_path.get(&row.path).cloned())
                .collect();
            serde_json::json!({ "key": group.key, "label": group.label, "entries": entries })
        })
        .collect()
}

/// This page's own half of the context: what it is, what it contains, what
/// contains it, and the trail from the root down to it.
fn page_context_values(
    path: &Path,
    fm: &IndexMap<String, YamlValue>,
    collected: &Collected,
    contents_links: &[NavLink],
    parent_link: Option<&NavLink>,
    audience: Option<&str>,
) -> serde_json::Map<String, JsonValue> {
    let viewer: Vec<&str> = audience.into_iter().collect();
    let mut values = template::page_values(fm, path, None, &viewer);
    let key = PathBuf::from(links::sanitize_rel_path(&path.to_string_lossy()));

    if let Some(entry) = collected.by_path.get(&key) {
        values.insert("page".into(), entry.clone());
    }
    // What contains this page and what it contains, from the archive's spine
    // when the caller walked one and from the page's own links otherwise — the
    // same choice `crate::nav` makes, so a template's `parent` and the
    // breadcrumb printed above it can never name two different pages.
    //
    // Each is the *entry* — the record `entries` holds, colour and date and
    // all — rather than a link cut down to a title and an href. A link this
    // site does not publish was dropped when it was resolved, so every one
    // that reaches here has an entry to be.
    let (children, parent) = match &collected.spine {
        Some(spine) => (
            spine
                .get(&key)
                .into_iter()
                .flatten()
                .filter_map(|child| collected.by_path.get(child))
                .cloned()
                .collect(),
            collected
                .parent_of
                .get(&key)
                .and_then(|container| collected.by_path.get(container))
                .cloned()
                .unwrap_or(JsonValue::Null),
        ),
        None => (
            contents_links
                .iter()
                .map(|link| collected.entry_of(link))
                .collect::<Vec<_>>(),
            parent_link
                .map(|link| collected.entry_of(link))
                .unwrap_or(JsonValue::Null),
        ),
    };
    values.insert("children".into(), JsonValue::Array(children));
    values.insert("parent".into(), parent);
    values.insert(
        "breadcrumbs".into(),
        JsonValue::Array(breadcrumbs_of(&key, collected)),
    );
    // Always present, even empty: `:::each{of=backlinks}` over a page nobody
    // links to should produce nothing, not an error about a name the context
    // does not hold. The same for the two typed keys, whose relation names are
    // the vault's own — a template naming one this archive does not declare gets
    // an empty repetition rather than a failed publish.
    values.insert(
        "backlinks".into(),
        JsonValue::Array(collected.backlinks.get(&key).cloned().unwrap_or_default()),
    );
    let empty = || JsonValue::Object(serde_json::Map::new());
    values.insert(
        "relations".into(),
        collected.relations.get(&key).cloned().unwrap_or_else(empty),
    );
    values.insert(
        "inbound".into(),
        collected.inbound.get(&key).cloned().unwrap_or_else(empty),
    );
    values
}

impl Collected {
    /// The entry a resolved nav link names.
    ///
    /// Falls back to the link's own title and href — for a link whose target
    /// published under a coordinate no entry claims, which `resolve_link`
    /// already makes rare and this makes harmless: a template reading `.title`
    /// and `.href` off it is still answered.
    fn entry_of(&self, link: &NavLink) -> JsonValue {
        self.by_href
            .get(&link.href)
            .and_then(|path| self.by_path.get(path))
            .cloned()
            .unwrap_or_else(|| serde_json::json!({ "title": link.title, "href": link.href }))
    }
}

/// The trail from the site's root down to one page, itself included.
///
/// Walked over `part_of` rather than over the nav tree, because the nav tree is
/// built from rendered pages and this runs before any of them exist. The walk
/// is bounded by the number of entries and refuses to revisit a path, so a
/// vault whose `part_of` links form a cycle produces a short trail instead of
/// hanging a publish.
fn breadcrumbs_of(from: &Path, collected: &Collected) -> Vec<JsonValue> {
    let mut trail: Vec<JsonValue> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut at = from.to_path_buf();
    for _ in 0..=collected.order.len() {
        if seen.contains(&at) {
            break;
        }
        let Some(entry) = collected.by_path.get(&at) else {
            break;
        };
        trail.push(entry.clone());
        seen.push(at.clone());
        let Some(parent) = collected.parent_of.get(&at) else {
            break;
        };
        at = parent.clone();
    }
    trail.reverse();
    trail
}

/// Reconstruct and render a whole site from stored sources.
///
/// When no source claims `is_root`, a front page is synthesized from the render
/// set (see [`synthesize_index`]). Under explicit-only audience visibility that
/// is the ordinary case, not a fallback: a vault's root document is private
/// unless its author tagged it, and promoting whichever entry happened to sort
/// first would make the site's front page depend on traversal order.
pub fn render_site(sources: &[SourceDoc], opts: &SiteOptions) -> SiteRender {
    PreparedSite::new(sources, Cow::Borrowed(opts)).render()
}

/// A site read and ready to draw, a page at a time.
///
/// Everything a page is drawn against that is the same for every page — each
/// source's metadata, the nav, what a template can name, the compiled shells —
/// worked out once. [`render_site`] is one of these drawn whole, so a page from
/// [`draw`](Self::draw) is the page that render writes.
///
/// A caller showing one page after another, such as a reader in a browser,
/// need not have every body to begin: metadata is all the preparation reads, so
/// the sources may arrive as their metadata blocks alone, each to be completed
/// with [`set_source`](Self::set_source) before its page is drawn.
pub struct PreparedSite<'a> {
    opts: Cow<'a, SiteOptions>,
    #[cfg(feature = "syntax-highlighting")]
    syntaxes: ResolvedSyntaxes,
    /// Every page, bodies unrendered: the front page first when it was
    /// synthesized, and then one per source.
    pages: Vec<PublishedPage>,
    synthesized: bool,
    prepared: Prepared,
    /// Where each destination is in `pages`.
    by_dest: HashMap<String, usize>,
    site_title: String,
    front_title: String,
    nav_tree: Vec<SiteNavNode>,
    order: ReadingOrder,
    renderer: HtmlRenderer,
    /// The site's own shell, when it has one that compiles.
    shell: Option<ShellTemplate>,
    /// Every shell a page names, by that name; `None` where it was not carried
    /// or would not compile.
    page_shells: HashMap<String, Option<ShellTemplate>>,
    template_error: Option<String>,
    page_shell_errors: Vec<String>,
}

/// One page, as [`PreparedSite::draw`] draws it.
pub struct DrawnPage {
    /// The page.
    pub page: RenderedPage,
    /// What went wrong in its templates, on the terms of
    /// [`SiteRender::body_template_errors`].
    pub template_errors: Vec<String>,
}

impl<'a> PreparedSite<'a> {
    /// Read `sources`' metadata and work out the site they make.
    ///
    /// `opts` is taken borrowed or owned; an owned one makes a site that can
    /// outlive the call that prepared it. The sources are not kept.
    pub fn new(sources: &[SourceDoc], opts: Cow<'a, SiteOptions>) -> Self {
        #[cfg(feature = "syntax-highlighting")]
        let syntaxes = resolve_syntaxes(&opts);
        let (mut pages, prepared) = prepare(sources, &opts);

        // Read the site's name off an **authored** root, before synthesis can add
        // one. A synthesized front page is named *after* the site, so asking it
        // what the site is called only returns the placeholder back, and would
        // title every page of a rootless site "… - Index".
        let site_title = opts
            .site_title
            .clone()
            .or_else(|| pages.iter().find(|p| p.is_root).map(|p| p.title.clone()))
            .unwrap_or_else(|| DEFAULT_SITE_TITLE.to_string());

        // Synthesized from metadata alone, which is all a front page lists — and
        // before the bodies, because the nav hangs the forest under it and the
        // bodies are rendered against that nav's reading order.
        let synthesized =
            !pages.iter().any(|p| p.is_root) && !pages.is_empty() && !opts.front_page_supplied;
        if synthesized {
            let index = synthesize_index(&pages, &opts);
            pages.insert(0, index);
        }

        let nav_tree = build_site_nav_tree(&pages, &opts.outline);
        let order = ReadingOrder::new(&nav_tree);
        let renderer = HtmlRenderer::with_style(opts.style.clone());

        // Compiled once for the whole site, not once per page: a template's errors
        // are about the template, and reporting them per page would say the same
        // thing as many times as the vault has entries.
        let extra_slots = opts
            .shell_extension
            .as_deref()
            .map(ShellExtension::slots)
            .unwrap_or_default();
        let (shell, template_error) = match opts.template.as_deref() {
            None => (None, None),
            Some(source) => match ShellTemplate::parse_with(source, extra_slots) {
                Ok(compiled) => (Some(compiled), None),
                Err(err) => (None, Some(err.to_string())),
            },
        };

        // Every shell a page named, compiled once per shell — not once per page
        // that named it. A poster template shared by forty entries is one template,
        // and a template that will not compile is one report.
        let mut page_shell_errors: Vec<String> = Vec::new();
        let mut page_templates: HashMap<String, Option<ShellTemplate>> = HashMap::new();
        for p in &pages {
            let Some(key) = p.shell.as_deref() else {
                continue;
            };
            if page_templates.contains_key(key) {
                continue;
            }
            let compiled = match opts.templates.get(key) {
                None => {
                    page_shell_errors.push(format!(
                        "{} asks for the shell {key:?}, which this site does not carry — \
                     it is rendered in the site's own shell",
                        p.source_path.display()
                    ));
                    None
                }
                Some(source) => match ShellTemplate::parse_with(source, extra_slots) {
                    Ok(compiled) => Some(compiled),
                    Err(err) => {
                        page_shell_errors.push(format!(
                            "the shell {key:?}, which {} asks for, will not compile ({err}) — \
                         it is rendered in the site's own shell",
                            p.source_path.display()
                        ));
                        None
                    }
                },
            };
            page_templates.insert(key.to_string(), compiled);
        }

        // The front door says an authored front page's title. A generated front
        // page is named after the site already.
        let front_title = pages
            .iter()
            .find(|p| p.is_root)
            .filter(|_| !synthesized)
            .map(|p| p.title.clone())
            .unwrap_or_else(|| site_title.clone());
        let by_dest = pages
            .iter()
            .enumerate()
            .map(|(i, p)| (p.dest_filename.clone(), i))
            .collect();

        Self {
            opts,
            #[cfg(feature = "syntax-highlighting")]
            syntaxes,
            pages,
            synthesized,
            prepared,
            by_dest,
            site_title,
            front_title,
            nav_tree,
            order,
            shell,
            renderer,
            page_shells: page_templates,
            template_error,
            page_shell_errors,
        }
    }

    /// Give a source its body, or a newer one: `markdown` is the whole source,
    /// as [`SourceDoc::markdown`] is. `false` when the site has no source at
    /// `path`.
    ///
    /// Only the body is taken. The site was worked out from the metadata it was
    /// prepared with, so a source whose metadata changed needs a new
    /// [`PreparedSite`].
    ///
    /// A page that shows another in place (`::page{src=…}`) shows the body this
    /// site holds for it, so a caller completing sources as it goes completes
    /// both.
    pub fn set_source(&mut self, path: &str, markdown: &str) -> bool {
        let key = PathBuf::from(links::sanitize_rel_path(path));
        let Some(&i) = self.prepared.by_path.get(&key) else {
            return false;
        };
        let parsed = &mut self.prepared.parsed[i];
        parsed.body = frontmatter::parse_or_empty(markdown)
            .map_or_else(|_| markdown.to_string(), |file| file.body);
        let page = &mut self.pages[i + usize::from(self.synthesized)];
        page.source_markdown = markdown.to_string();
        (page.layout, page.shell) = frame_of(&page.source_path, parsed);
        true
    }

    /// Draw the page published at `dest`, such as `subdir/child.html` — a
    /// synthesized front page included, at `index.html`. `None` when the site
    /// has no such page.
    ///
    /// [`SiteOptions::draw`] is not consulted: the page to draw is the one
    /// named.
    pub fn draw(&self, dest: &str) -> Option<DrawnPage> {
        let &i = self.by_dest.get(dest)?;
        let mut page = self.pages[i].clone();
        let (values, mut template_errors) = match self.source_index(i) {
            Some(source) => self.bodies().draw(source).fill(&mut page),
            None => Default::default(),
        };
        let by_dest = self
            .pages
            .iter()
            .enumerate()
            .map(|(at, p)| (p.dest_filename.clone(), if at == i { &page } else { p }))
            .collect();
        let (page, frame_errors) = self.draw_page(i, &page, &values, &by_dest);
        template_errors.extend(frame_errors);
        Some(DrawnPage {
            page,
            template_errors,
        })
    }

    /// Draw the site: every page [`SiteOptions::draw`] asks for, and the files
    /// beside them.
    fn render(mut self) -> SiteRender {
        let asked: Vec<bool> = (0..self.pages.len()).map(|i| self.asked(i)).collect();
        let bodies = each_index(self.pages.len(), |i| {
            let source = self.source_index(i).filter(|_| asked[i])?;
            Some(self.bodies().draw(source))
        });
        let mut body_template_errors = Vec::new();
        let mut values = Vec::with_capacity(self.pages.len());
        for (page, body) in self.pages.iter_mut().zip(bodies) {
            let (page_values, reports) = body.map(|body| body.fill(page)).unwrap_or_default();
            values.push(page_values);
            body_template_errors.extend(reports);
        }

        let by_dest: HashMap<String, &PublishedPage> = self
            .pages
            .iter()
            .map(|p| (p.dest_filename.clone(), p))
            .collect();
        let drawn = each_index(self.pages.len(), |i| {
            let page = &self.pages[i];
            if asked[i] {
                self.draw_page(i, page, &values[i], &by_dest)
            } else {
                (rendered(page, String::new()), Vec::new())
            }
        });
        let mut out_pages = Vec::with_capacity(drawn.len());
        for (page, reports) in drawn {
            out_pages.push(page);
            body_template_errors.extend(reports);
        }

        SiteRender {
            pages: out_pages,
            assets: self.assets(),
            #[cfg(feature = "syntax-highlighting")]
            syntax_errors: self.syntaxes.warnings().to_vec(),
            #[cfg(not(feature = "syntax-highlighting"))]
            syntax_errors: Vec::new(),
            template_error: self.template_error,
            page_shell_errors: self.page_shell_errors,
            body_template_errors,
        }
    }

    /// Whether [`SiteOptions::draw`] asks for page `i`.
    fn asked(&self, i: usize) -> bool {
        self.opts.draw.as_ref().is_none_or(|draw| {
            self.source_index(i).is_some()
                && draw.contains(self.pages[i].source_path.to_string_lossy().as_ref())
        })
    }

    /// The source page `i` is drawn from: `None` for a synthesized front page.
    fn source_index(&self, i: usize) -> Option<usize> {
        i.checked_sub(usize::from(self.synthesized))
    }

    fn bodies(&self) -> Bodies<'_> {
        Bodies {
            pages: &self.pages[usize::from(self.synthesized)..],
            opts: &self.opts,
            prepared: &self.prepared,
            order: &self.order,
            #[cfg(feature = "syntax-highlighting")]
            syntaxes: self.syntaxes.get(),
        }
    }

    fn base_url(&self) -> &str {
        self.opts.base_url.as_deref().unwrap_or("")
    }

    fn writes_feeds(&self) -> bool {
        self.opts.generate_feeds && !self.base_url().is_empty()
    }

    /// Put page `i`, its body drawn, in its frame. `values` is its own half of
    /// the template context, and `by_dest` every page by where it lands, which
    /// is how an extension reads what a page lists off the pages themselves.
    fn draw_page(
        &self,
        i: usize,
        p: &PublishedPage,
        values: &serde_json::Map<String, JsonValue>,
        by_dest: &HashMap<String, &PublishedPage>,
    ) -> (RenderedPage, Vec<String>) {
        let opts = self.opts.as_ref();
        let base_url = self.base_url();
        let generated = self.source_index(i).is_none();
        let nav = nav_for_page(&self.nav_tree, &p.dest_filename, &self.pages);
        // The site's header and footer, rendered *for this page*: against its
        // context, at its depth. A synthesized front page has no context of
        // its own to render them against, so it takes them against the site's
        // alone.
        let context = template::Context::new(&self.prepared.collected.context, values);
        let mut reports = Vec::new();
        let mut frame = |doc: Option<&FrameDoc>, what: &str| {
            doc.map(|doc| {
                render_frame_doc(
                    doc,
                    what,
                    p,
                    context,
                    opts,
                    &self.prepared.path_to_filename,
                    #[cfg(feature = "syntax-highlighting")]
                    self.syntaxes.get(),
                    &mut reports,
                )
            })
            .unwrap_or_default()
        };
        let site_header = frame(opts.header.as_ref(), "header");
        let site_footer = frame(opts.footer.as_ref(), "footer");
        let seo = if opts.generate_seo {
            page::generate_seo_meta(p, &self.site_title, base_url)
        } else {
            String::new()
        };
        // Which document this page is, whatever `generate_seo` said: a gated
        // site with no address still has documents, and naming one is for a
        // reader's annotation layer rather than for a crawler.
        let identity = page::generate_identity_meta(
            p,
            opts.identifiers
                .get(p.source_path.to_string_lossy().as_ref())
                .map(Vec::as_slice)
                .unwrap_or_default(),
        );
        // What this page's declared relations point at, for whatever reads
        // the page rather than its body: the same edges a template reads as
        // `relations`, already narrowed to what this site publishes.
        let relation_links = self
            .prepared
            .collected
            .relations
            .get(&PathBuf::from(links::sanitize_rel_path(
                &p.source_path.to_string_lossy(),
            )))
            .map(|relations| {
                page::generate_relation_links(
                    relations,
                    &links::root_prefix(&p.dest_filename),
                    identity.is_empty(),
                )
            })
            .unwrap_or_default();
        // Advertised on exactly the condition the files are written under
        // below, so a render with no base URL never puts a
        // `<link rel="alternate">` on a page pointing at a `feed.xml` it skips.
        let feeds = if self.writes_feeds() {
            page::generate_feed_link_tags(&links::root_prefix(&p.dest_filename))
        } else {
            String::new()
        };
        // The page's own shell when it named one this render could compile,
        // and the site's otherwise — which is also what a page that named a
        // shell nobody could load falls back to.
        let shell = p
            .shell
            .as_deref()
            .and_then(|key| self.page_shells.get(key))
            .and_then(Option::as_ref)
            .or(self.shell.as_ref());
        let html = self.renderer.render_page_in_site(
            p,
            &PageContext {
                site_title: &self.site_title,
                nav: &nav,
                seo_meta: &seo,
                identity_meta: &identity,
                relation_links: &relation_links,
                feed_links: &feeds,
                // The page's own language when it declared one, and the site's
                // otherwise — the same shape as its own shell above, for the
                // same reason: what is true of one document is written in that
                // document.
                lang: p.lang.as_deref().unwrap_or(&opts.lang),
                template: shell,
                site_header: &site_header,
                site_footer: &site_footer,
                extension: opts.shell_extension.as_deref(),
                pages: by_dest,
                front_title: &self.front_title,
                // A generated front page under containment is a list of the
                // pages the nav holds; grouped, its body is the grouping.
                generated_listing: generated
                    && matches!(opts.arrangement, Arrangement::Containment),
            },
        );
        (rendered(p, html), reports)
    }

    /// The files beside the pages.
    fn assets(&self) -> Vec<(String, Vec<u8>)> {
        let (opts, pages, base_url) = (self.opts.as_ref(), &self.pages, self.base_url());
        // Static assets (style.css + favicon) always; supplementary files need a base URL.
        let mut assets = self.renderer.static_assets();
        if !base_url.is_empty() {
            if opts.generate_seo {
                assets.push((
                    "sitemap.xml".to_string(),
                    page::generate_sitemap(pages, base_url).into_bytes(),
                ));
                assets.push((
                    "robots.txt".to_string(),
                    page::generate_robots_txt(base_url, true).into_bytes(),
                ));
            }
            // Every body is in a feed, and a partial draw rendered only some.
            if self.writes_feeds() && opts.draw.is_none() {
                let root = pages.iter().find(|p| p.is_root);
                let desc = root.and_then(|r| r.description.as_deref()).unwrap_or("");
                let author = root.and_then(|r| r.author.as_deref()).unwrap_or("");
                assets.push((
                    "feed.xml".to_string(),
                    page::generate_atom_feed(pages, &self.site_title, base_url, desc, author)
                        .into_bytes(),
                ));
                assets.push((
                    "rss.xml".to_string(),
                    page::generate_rss_feed(pages, &self.site_title, base_url, desc, author)
                        .into_bytes(),
                ));
            }
        }

        assets
    }
}

/// `page` as a render hands it back, drawn as `html`.
fn rendered(page: &PublishedPage, html: String) -> RenderedPage {
    RenderedPage {
        dest_filename: page.dest_filename.clone(),
        html,
        id: page.id.clone(),
        styles: page.styles.clone(),
        scripts: page.scripts.clone(),
    }
}

// ── Per-page reconstruction ─────────────────────────────────────────────────

/// How a page is framed: its layout, and the shell it asks for by name.
///
/// The one part of a skeleton that is read off the body too, since a whole HTML
/// document frames itself.
fn frame_of(path: &Path, parsed: &frontmatter::ParsedFile) -> (PageLayout, Option<String>) {
    let fm = &parsed.frontmatter;
    let layout = PageLayout::for_document(
        frontmatter::get_string(fm, "layout"),
        ContentFormat::from_extension(path).unwrap_or(ContentFormat::Markdown),
        &parsed.body,
    );
    // Only for a page that wears a shell at all: `bare` and `verbatim` are
    // statements that this page carries its own frame, and recording a
    // request they cannot act on would report a missing template for a page
    // that was never going to use one.
    let shell = match layout {
        PageLayout::Site => frontmatter::get_string(fm, "shell")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
        PageLayout::Bare | PageLayout::Verbatim => None,
    };
    (layout, shell)
}

/// A page from its metadata alone: everything a [`PublishedPage`] carries
/// except its body, which [`Bodies::draw`] renders once the whole site is known.
fn page_skeleton(
    s: &SourceDoc,
    parsed: &frontmatter::ParsedFile,
    opts: &SiteOptions,
    path_to_filename: &HashMap<PathBuf, String>,
    title_map: &HashMap<PathBuf, String>,
    resolver: &Resolver,
) -> PublishedPage {
    let fm = &parsed.frontmatter;

    let current_path = PathBuf::from(&s.path);
    let dest_filename = path_to_filename
        .get(&PathBuf::from(links::sanitize_rel_path(&s.path)))
        .cloned()
        .unwrap_or_else(|| dest_for(&s.path, s.is_root, fm));

    let title = frontmatter::get_string(fm, "title")
        .map(String::from)
        .unwrap_or_else(|| {
            Path::new(&s.path)
                .file_stem()
                .and_then(|x| x.to_str())
                .unwrap_or("Untitled")
                .to_string()
        });

    // Resolve only against THIS audience's rendered set: a `contents`/`part_of`
    // link whose target was excluded for this audience is dropped, so it never
    // surfaces as a dead nav/breadcrumb entry that 404s. The render set is the
    // manifest — no separate per-audience list is needed.
    let contents_links: Vec<NavLink> = frontmatter::get_string_array(fm, "contents")
        .into_iter()
        .filter_map(|child| {
            resolve_link(&child, &current_path, path_to_filename, title_map, resolver)
        })
        .collect();

    let parent_link = frontmatter::get_string(fm, "part_of")
        .and_then(|p| resolve_link(p, &current_path, path_to_filename, title_map, resolver));

    let (layout, shell) = frame_of(&current_path, parsed);

    let nav_order = fm.get("nav_order").and_then(|v| match v {
        YamlValue::Int(i) => Some(*i as i32),
        YamlValue::Float(f) => Some(*f as i32),
        YamlValue::String(st) => st.parse::<i32>().ok(),
        _ => None,
    });

    let created = opts.date_fields.created_in(fm).map(String::from);
    let updated = opts.date_fields.updated_in(fm).map(String::from);
    let date_of_document = frontmatter::get_string(fm, "date_of_document").map(String::from);
    // One line, because the chain, the grain and the multi-valued case are all
    // the view spec's to answer — including the two spellings a field permits
    // (`people: Grandpa` and `people: [Grandpa, Nan]`), which prov reads the
    // same way.
    let group_keys = group_labels(
        opts.arrangement
            .keys_of(&current_path, &YamlValue::Mapping(fm.clone())),
        &current_path,
        resolver,
    );

    let styles = resolve_asset_paths(fm, "styles", &current_path);
    let scripts = resolve_asset_paths(fm, "scripts", &current_path);
    let start_with = frontmatter::get_string(fm, "start_with")
        .and_then(|l| resolve_link(l, &current_path, path_to_filename, title_map, resolver));
    // Resolved like `styles:` — against the sidecar, to a path below the root —
    // because the page that shows it is the parent, not the sidecar.
    let picture = crate::attachment::picture_of(fm)
        .map(|payload| {
            let link = prov::Link::parse_path_only(payload);
            prov::link::resolve(&current_path, &link.target)
                .to_string_lossy()
                .into_owned()
        })
        .filter(|p| {
            opts.published_files
                .as_ref()
                .is_none_or(|files| files.contains(p))
        });

    // The same resolution as an embed's destination, and the same filter as
    // `picture`'s: a cover is shown only where a browser can draw it and this
    // site ships it — a portrait the page's audience may not see falls back to
    // the page's colour rather than to a broken image.
    let cover = frontmatter::get_string(fm, "cover")
        .map(prov::link::Link::parse)
        .filter(|link| link.is_path_target())
        .map(|link| {
            prov::link::resolve(&current_path, &link.target)
                .to_string_lossy()
                .into_owned()
        })
        .filter(|p| crate::attachment::is_drawable(p))
        .filter(|p| {
            opts.published_files
                .as_ref()
                .is_none_or(|files| files.contains(p))
        });

    PublishedPage {
        source_path: current_path,
        dest_filename,
        title,
        rendered_body: String::new(),
        markdown_body: String::new(),
        contents_links,
        parent_link,
        is_root: s.is_root,
        description: frontmatter::get_string(fm, "description").map(String::from),
        author: frontmatter::get_string(fm, "author").map(String::from),
        created,
        updated,
        date_of_document,
        group_keys,
        attachments: frontmatter::get_string_array(fm, "attachments"),
        styles,
        scripts,
        layout,
        setting: crate::setting::PageSetting::read(fm),
        shell,
        // Unlike `shell`, read for every layout that writes a document at all:
        // a `bare` page still gets an `<html lang>` from this crate, and the
        // language it is in is a fact about the document rather than a request
        // for a frame.
        lang: frontmatter::get_string(fm, "lang")
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from),
        nav_title: frontmatter::get_string(fm, "nav_title").map(String::from),
        nav_order,
        hide_from_nav: fm
            .get("hide_from_nav")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        hide_from_feed: fm
            .get("hide_from_feed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        id: frontmatter::get_string(fm, "id").map(String::from),
        source_markdown: s.markdown.clone(),
        headings: Vec::new(),
        toc: fm.get("toc").and_then(|v| v.as_bool()).unwrap_or(true),
        color: frontmatter::get_string(fm, "color").and_then(color_name),
        start_with,
        picture,
        cover,
    }
}

/// A frontmatter `color:` as the name a stylesheet can select on, or `None`
/// when it is not one. A name is lowercase letters, digits and hyphens; a hex,
/// a space or a quote is not a name, and would not be safe in a class list.
fn color_name(value: &str) -> Option<String> {
    let name = value.trim();
    (!name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
    .then(|| name.to_string())
}

impl Bodies<'_> {
    /// Render the body of source `i`: template → twig → heading anchors → link
    /// rewrite.
    fn draw(&self, i: usize) -> DrawnBody {
        // A page with no outline still has the name, so a template over it is
        // answered with nothing rather than an error.
        fn without_headings(
            html: String,
            markdown: String,
            mut values: serde_json::Map<String, JsonValue>,
        ) -> DrawnBody {
            values.insert("headings".into(), JsonValue::Array(Vec::new()));
            DrawnBody {
                html,
                markdown,
                values,
                ..DrawnBody::default()
            }
        }

        let Self {
            opts,
            prepared,
            #[cfg(feature = "syntax-highlighting")]
            syntaxes,
            ..
        } = *self;
        let (page, parsed) = (&self.pages[i], &prepared.parsed[i]);
        let (collected, path_to_filename) = (&prepared.collected, &prepared.path_to_filename);
        let mut reports = Vec::new();
        let audience = opts.audience.as_deref();
        let fm = &parsed.frontmatter;
        let current_path = page.source_path.as_path();
        let format = ContentFormat::from_extension(current_path).unwrap_or(ContentFormat::Markdown);

        let mut values = page_context_values(
            current_path,
            fm,
            collected,
            &page.contents_links,
            page.parent_link.as_ref(),
            audience,
        );
        let (prev, next) = self.order.neighbours(&page.dest_filename);
        values.insert(
            "prev".into(),
            prev.map(|link| collected.entry_of(link))
                .unwrap_or(JsonValue::Null),
        );
        values.insert(
            "next".into(),
            next.map(|link| collected.entry_of(link))
                .unwrap_or(JsonValue::Null),
        );

        // A `verbatim` page skips everything: a hand-authored HTML file is a
        // document someone designed, and rewriting anything inside it is exactly
        // the kind of help it asked not to be given. Its headings are its own too.
        if page.layout.is_verbatim() {
            return without_headings(parsed.body.clone(), parsed.body.clone(), values);
        }

        // An attachment's body is its payload, and the sidecar wrote no prose to
        // expand: the page is the embed, and the headings are none. Before the
        // Markdown pass rather than through it so a title containing `_` or `*`
        // reaches the `alt` as written.
        if let Some(payload) = crate::attachment::payload_of(fm) {
            let (html, markdown) = crate::attachment::render(&page.title, payload);
            return without_headings(html, markdown, values);
        }

        // A held manifest's files are kept elsewhere: its body says so, and
        // where its rows are. A page that also has words of its own (an album
        // written as a page) shows them first, and the collection after them.
        let held =
            crate::manifest::held_of(fm, current_path, opts.published_files.as_ref()).map(|held| {
                let prefix = crate::links::root_prefix(&page.dest_filename);
                crate::manifest::render_held(&held, &prefix)
            });
        let held = match held {
            Some((html, markdown)) if parsed.body.trim().is_empty() => {
                return without_headings(html, markdown, values);
            }
            held => held,
        };

        // A manifest node's body is the files it covers, on the same terms. (A
        // held one lists none, and was drawn above.)
        if held.is_none()
            && let Some(rows) =
                crate::manifest::rows_of(fm, current_path, opts.published_files.as_ref())
        {
            let prefix = crate::links::root_prefix(&page.dest_filename);
            let (html, markdown) = crate::manifest::render(&rows, &prefix);
            return without_headings(html, markdown, values);
        }

        // Always present so `:::each{of=headings}` over a page with none produces
        // nothing rather than an error — and a body that *names* it is expanded
        // twice below, because a page's headings are not known until its template
        // has run: a template that generates its headings still gets them listed.
        values.insert("headings".into(), JsonValue::Array(Vec::new()));
        // A node the body draws in place (`::album{src=…}`) stands as a marker
        // through the render, and is drawn once the page's own links are
        // rewritten — see [`embed`].
        let (marked, embeds) = embed::mark(&parsed.body, format, current_path);
        let (expanded, html, headings) = render_source_body(
            &marked,
            format,
            template::Context::new(&collected.context, &values),
            audience,
            current_path,
            &mut reports,
            #[cfg(feature = "syntax-highlighting")]
            syntaxes,
        );
        values.insert("headings".into(), headings_value(&headings));
        let (expanded, html, headings) = if !headings.is_empty() && parsed.body.contains("headings")
        {
            render_source_body(
                &marked,
                format,
                template::Context::new(&collected.context, &values),
                audience,
                current_path,
                // The first pass already said what there was to say.
                &mut Vec::new(),
                #[cfg(feature = "syntax-highlighting")]
                syntaxes,
            )
        } else {
            (expanded, html, headings)
        };

        // Rewrite internal document links last, so a heading anchor's own `#id`
        // is not a link this pass would try to resolve. The empty workspace dir
        // means canonical paths are used directly as `path_to_filename` keys.
        let mut html = links::transform_links_with_files(
            &html,
            current_path,
            path_to_filename,
            Path::new(""),
            &page.dest_filename,
            opts.published_files.as_ref(),
        );
        if !embeds.is_empty() {
            let site = Drawable {
                pages: self.pages,
                prepared,
            };
            html = embed::fill(&html, embeds.len(), |n| {
                site.draw(&embeds[n], &page.dest_filename, opts, true)
            });
        }
        let mut markdown = expanded;
        if let Some((held_html, held_markdown)) = held {
            html.push_str(&held_html);
            markdown.push('\n');
            markdown.push_str(&held_markdown);
        }
        DrawnBody {
            html,
            markdown,
            headings,
            values,
            reports,
        }
    }
}

/// What a page may draw in place: the site's own sources, which are only what
/// its gate admitted. See [`embed`].
struct Drawable<'a> {
    pages: &'a [PublishedPage],
    prepared: &'a Prepared,
}

impl Drawable<'_> {
    /// The drawing for `found` on the page published at `dest`, or `None` —
    /// nothing in its place — when the node it names is not in this site, or
    /// is not what the directive draws.
    ///
    /// A page drawn in a page draws its own albums but not its own pages
    /// (`pages` false): one level of transclusion, so two pages that draw
    /// each other cannot recurse.
    fn draw(
        &self,
        found: &embed::Found,
        dest: &str,
        opts: &SiteOptions,
        pages: bool,
    ) -> Option<String> {
        let key = PathBuf::from(links::sanitize_rel_path(&found.target.to_string_lossy()));
        let &i = self.prepared.by_path.get(&key)?;
        let fm = &self.prepared.parsed[i].frontmatter;
        let path = self.pages[i].source_path.as_path();
        let prefix = links::root_prefix(dest);
        let href = format!("{prefix}{}", self.prepared.path_to_filename.get(&key)?);
        let title = frontmatter::get_string(fm, "title")
            .map(str::to_string)
            .unwrap_or_else(|| {
                filename_to_title(&path.file_stem().unwrap_or_default().to_string_lossy())
            });
        match found.name.as_str() {
            embed::ALBUM => {
                let gallery =
                    match crate::manifest::held_of(fm, path, opts.published_files.as_ref()) {
                        Some(held) => crate::manifest::render_held(&held, &prefix).0,
                        None => {
                            let rows =
                                crate::manifest::rows_of(fm, path, opts.published_files.as_ref())?;
                            crate::manifest::render(&rows, &prefix).0
                        }
                    };
                Some(format!(
                    "<figure class=\"embedded-album\"><figcaption><a href=\"{}\">{}</a></figcaption>{gallery}</figure>\n",
                    page::html_escape(&href),
                    page::html_escape(&title),
                ))
            }
            // The page's words, read-only, in the coordinates of the page
            // drawing them: its links are its own, resolved from where it is
            // written and spelled from where it is shown. Its body is the one
            // the site holds, which collection already filtered for the
            // site's audience, and a page the gate held back is not held at
            // all — so a reader who cannot see it sees nothing here.
            embed::PAGE if pages => {
                if crate::attachment::payload_of(fm).is_some()
                    || crate::manifest::rows_of(fm, path, None).is_some()
                {
                    return None;
                }
                let format = ContentFormat::from_extension(path).unwrap_or(ContentFormat::Markdown);
                let (marked, inner) = embed::mark(&self.prepared.parsed[i].body, format, path);
                let html = body::render_body(&marked, format);
                let html = links::transform_links_with_files(
                    &html,
                    path,
                    &self.prepared.path_to_filename,
                    Path::new(""),
                    dest,
                    opts.published_files.as_ref(),
                );
                let html = embed::fill(&html, inner.len(), |n| {
                    self.draw(&inner[n], dest, opts, false)
                });
                Some(format!(
                    "<section class=\"embedded-page\"><header><a href=\"{}\">{}</a></header>\n{html}</section>\n",
                    page::html_escape(&href),
                    page::html_escape(&title),
                ))
            }
            _ => None,
        }
    }
}

/// Template → twig → heading anchors, for a body that is not verbatim.
///
/// Returns the expanded source, the anchored HTML, and the headings found.
///
/// The stored body is already visibility-filtered; template expansion still
/// needs to run (sources are stored pre-template). `template::render*`
/// re-applies visibility, which finds nothing left to remove, and then expands
/// the directives.
///
/// A template that will not expand still publishes its own source — there is no
/// better body to publish — and the page names itself in `reports`, which
/// `render_site` carries out as `SiteRender::body_template_errors`, on the
/// principle the shell templates hold to: silently serving the wrong thing is
/// how a broken theme survives a release.
///
/// The format is the *document's*, read off its extension, not the vault's
/// `content_format`: one site can hold a `.md` transcription beside the `.html`
/// artifact it transcribes, and each has to be parsed as what it is. A path
/// with no recognized extension falls back to Markdown.
fn render_source_body(
    body: &str,
    format: ContentFormat,
    context: template::Context<'_>,
    audience: Option<&str>,
    at: &Path,
    reports: &mut Vec<String>,
    #[cfg(feature = "syntax-highlighting")] syntaxes: &crate::syntax::Syntaxes,
) -> (String, String, Vec<Heading>) {
    let mut warnings = Vec::new();
    let rendered = match audience {
        Some(a) => template::render_for_audiences(body, format, context, &[a], &mut warnings),
        None => template::render(body, format, context, &mut warnings),
    };
    reports.extend(
        warnings
            .into_iter()
            .map(|w| format!("{}: {w}", at.display())),
    );
    let expanded = match rendered {
        Ok(body) => body,
        Err(err) => {
            reports.push(format!(
                "{}: {err} — the page is published as its own source",
                at.display()
            ));
            body.to_string()
        }
    };

    // The site's grammars, not the built-in set that plain `render_body`
    // reaches for: a site that declared one of its own declared it to be used
    // here.
    #[cfg(feature = "syntax-highlighting")]
    let converted = body::render_body_with(&expanded, format, syntaxes);
    #[cfg(not(feature = "syntax-highlighting"))]
    let converted = body::render_body(&expanded, format);
    let (anchored, headings) = crate::headings::anchor_headings(&converted);
    (expanded, anchored, headings)
}

/// `headings`, as a template names it: a list of `{level, id, text}`.
fn headings_value(headings: &[Heading]) -> JsonValue {
    JsonValue::Array(
        headings
            .iter()
            .map(|h| serde_json::json!({ "level": h.level, "id": h.id, "text": h.text }))
            .collect(),
    )
}

/// Render the site's header or footer document for one page.
///
/// The same pipeline a body goes through — template expansion against the
/// page's context, `:vis` filtering for the site's audience, twig, link
/// rewriting to the page's depth — minus the heading anchors, since a frame is
/// not part of the page's outline. The document's own metadata block, if it
/// carries one, is stripped and otherwise unread: a frame is not an entry.
///
/// Relative links in it resolve against *its* path, so a header at
/// `.config/sites/docs/header.md` reaches `about.md` as `/about.md` (or
/// `../../../about.md`) and the rewrite lands the link wherever the page is.
#[allow(clippy::too_many_arguments)]
fn render_frame_doc(
    doc: &FrameDoc,
    what: &str,
    page: &PublishedPage,
    context: template::Context<'_>,
    opts: &SiteOptions,
    path_to_filename: &HashMap<PathBuf, String>,
    #[cfg(feature = "syntax-highlighting")] syntaxes: &crate::syntax::Syntaxes,
    reports: &mut Vec<String>,
) -> String {
    let at = Path::new(&doc.path);
    let format = ContentFormat::from_extension(at).unwrap_or(ContentFormat::Markdown);
    let body = frontmatter::parse_or_empty(&doc.source)
        .map(|parsed| parsed.body)
        .unwrap_or_else(|_| doc.source.clone());

    let mut warnings = Vec::new();
    let rendered = match opts.audience.as_deref() {
        Some(a) => template::render_for_audiences(&body, format, context, &[a], &mut warnings),
        None => template::render(&body, format, context, &mut warnings),
    };
    reports.extend(
        warnings
            .into_iter()
            .map(|w| format!("site {what} {}: {w}", at.display())),
    );
    let expanded = match rendered {
        Ok(body) => body,
        Err(err) => {
            reports.push(format!(
                "site {what} {}: {err} — it is published as its own source",
                at.display()
            ));
            body
        }
    };

    #[cfg(feature = "syntax-highlighting")]
    let converted = body::render_body_with(&expanded, format, syntaxes);
    #[cfg(not(feature = "syntax-highlighting"))]
    let converted = body::render_body(&expanded, format);
    links::transform_links_with_files(
        &converted,
        at,
        path_to_filename,
        Path::new(""),
        &page.dest_filename,
        opts.published_files.as_ref(),
    )
}

/// Resolve a frontmatter list of asset references (`styles`, `scripts`) into
/// paths below the site root.
///
/// A vault names a file either from its own root (`/assets/theme.css`, prov's
/// `path_style: root`) or relative to the document holding the reference
/// (`../assets/theme.css`); both spellings mean one file, and both arrive here.
/// Resolving them the way [`resolve_link`] resolves a `contents:` entry — and
/// the way [`crate::links::transform_links`] rebases an `<img src>` in the body
/// — is what makes a stylesheet named from a nested entry point at the same
/// object as one named from the front page.
///
/// The paths are **not** sanitized, matching how an attachment's own `src`
/// survives the body: a file keeps the name it has on disk, and the caller
/// copying it there is the same caller that copies attachments.
fn resolve_asset_paths(fm: &prov::Mapping, key: &str, current_relative: &Path) -> Vec<String> {
    frontmatter::get_string_array(fm, key)
        .iter()
        .filter_map(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let link = prov::Link::parse_path_only(trimmed);
            Some(
                prov::link::resolve(current_relative, &link.target)
                    .to_string_lossy()
                    .into_owned(),
            )
        })
        .collect()
}

// ── Generated index ─────────────────────────────────────────────────────────

/// The heading a page with nothing to group by is filed under.
const UNGROUPED: &str = "Other";

/// What a site is called when nobody said — no [`SiteOptions::site_title`], and
/// no authored root page to take a title from.
///
/// It is deliberately a word about the *thing* rather than about its front page.
/// The generated index answers to it too, so a site with no name reads
/// "Site" everywhere instead of disagreeing with itself; and a caller that
/// knows better — the CLI has the site's label, the server has its name —
/// should pass one rather than land here.
const DEFAULT_SITE_TITLE: &str = "Site";

/// Build a front page for a site whose render set contains none.
///
/// The page is a real [`PublishedPage`] with `is_root` set, so everything
/// downstream — nav, breadcrumbs, SEO, sitemap, feeds — treats it exactly like
/// an authored index and needs no special case. Its `contents_links` are the
/// entries in arrangement order, which is what makes
/// [`build_site_nav_tree`] hang the forest
/// underneath it.
///
/// Under [`Arrangement::Containment`] it lists the forest roots — the pages
/// nothing in this site contains, because the gate or the view removed whatever
/// did — and lets containment show the rest. Under [`Arrangement::Grouped`] it lists every entry under its group's
/// heading, because a site that declared an arrangement asked to be read that
/// way rather than by hierarchy.
pub fn synthesize_index(pages: &[PublishedPage], opts: &SiteOptions) -> PublishedPage {
    // The site's title, not a title of its own: this page *is* the site's front
    // door, and naming it separately is what made a rootless site call itself
    // "Index" in its `<title>`, its `og:site_name` and its feeds.
    let title = opts
        .site_title
        .clone()
        .unwrap_or_else(|| DEFAULT_SITE_TITLE.to_string());

    let (body, links) = match &opts.arrangement {
        Arrangement::Containment => {
            let roots = forest_roots(pages, &opts.outline);
            (render_entry_list(&roots), nav_links(&roots))
        }
        Arrangement::Grouped(_) => {
            let groups = group_entries(pages, opts.arrangement.is_chronological());
            let ordered: Vec<&PublishedPage> = groups
                .iter()
                .flat_map(|(_, ps)| ps.iter().copied())
                .collect();
            (render_groups(&groups), nav_links(&ordered))
        }
    };

    // Group headings get anchors like any body's, so a dated site's front
    // page has an outline and a month can be linked to.
    let (body, headings) = crate::headings::anchor_headings(&body);

    PublishedPage {
        source_path: PathBuf::from("index.md"),
        dest_filename: "index.html".to_string(),
        title,
        rendered_body: body,
        markdown_body: String::new(),
        contents_links: links,
        parent_link: None,
        is_root: true,
        description: None,
        author: None,
        created: None,
        updated: None,
        date_of_document: None,
        group_keys: Vec::new(),
        attachments: Vec::new(),
        styles: Vec::new(),
        scripts: Vec::new(),
        layout: PageLayout::default(),
        setting: Default::default(),
        shell: None,
        // No frontmatter to declare one: a synthesized index is the site
        // speaking about itself, so it is in the site's language.
        lang: None,
        nav_title: None,
        nav_order: None,
        hide_from_nav: false,
        // A generated index is a listing of entries that are themselves in the
        // feed; syndicating it too would put a duplicate of the whole site at
        // the top of every reader.
        hide_from_feed: true,
        // No ARK: nothing in the vault corresponds to this page, so there is no
        // document identity to mint one against.
        id: None,
        source_markdown: String::new(),
        headings,
        toc: true,
        color: None,
        start_with: None,
        picture: None,
        cover: None,
    }
}

/// A page's group keys as the groups it files under are named: each reference
/// by its source's title, each other key as written, and a source two of the
/// page's links name (`[Grandma](id:…)` beside `[Nan](ruth.md)`) once.
fn group_labels(keys: Vec<String>, doc: &Path, resolver: &Resolver) -> Vec<String> {
    let mut labels: Vec<String> = Vec::with_capacity(keys.len());
    for key in keys {
        let label = resolver.group_label(doc, key);
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels
}

/// Group pages for a grouped arrangement. Date groups come back newest first,
/// field groups alphabetically; the ungrouped bucket is always last so a page
/// missing its grouping value is still reachable rather than dropped.
fn group_entries(pages: &[PublishedPage], descending: bool) -> Vec<(String, Vec<&PublishedPage>)> {
    let mut groups: BTreeMap<String, Vec<&PublishedPage>> = BTreeMap::new();
    let mut ungrouped: Vec<&PublishedPage> = Vec::new();

    for page in pages {
        if page.hide_from_nav {
            continue;
        }
        if page.group_keys.is_empty() {
            ungrouped.push(page);
            continue;
        }
        // A page with several values for the grouping field appears under each,
        // which is what a field lens means: filing under `people` puts a story
        // about two people in both their groups.
        for key in &page.group_keys {
            groups.entry(key.clone()).or_default().push(page);
        }
    }

    // A calendar reads newest-first, an A–Z index reads A-first: `descending`
    // is the grain's answer (`Arrangement::is_chronological`), not the field's.
    let mut out: Vec<(String, Vec<&PublishedPage>)> = groups.into_iter().collect();
    if descending {
        out.reverse();
    }
    for (_, entries) in &mut out {
        sort_entries(entries, descending);
    }
    if !ungrouped.is_empty() {
        sort_entries(&mut ungrouped, descending);
        out.push((UNGROUPED.to_string(), ungrouped));
    }
    out
}

/// Sort entries within a group: by date when the arrangement is dated (newest
/// first, undated last), else by title.
///
/// The dated order is [`page::newest_first`] — the comparator the feeds use —
/// rather than a second implementation of it. Two orderings of one set of
/// entries is one ordering that will drift, and the drift shows up as a site
/// whose front page and whose feed disagree about what came first.
fn sort_entries(entries: &mut [&PublishedPage], by_date: bool) {
    if by_date {
        entries.sort_by(|a, b| page::newest_first(a, b));
    } else {
        entries.sort_by(|a, b| a.title.cmp(&b.title));
    }
}

/// `<ul>` of links to entries.
fn render_entry_list(entries: &[&PublishedPage]) -> String {
    let mut out = String::from("<ul class=\"entry-list\">\n");
    for page in entries {
        out.push_str(&format!(
            "<li><a href=\"{}\">{}</a>{}</li>\n",
            page::html_escape(&page.dest_filename),
            page::html_escape(page.nav_title.as_deref().unwrap_or(&page.title)),
            match page.description.as_deref() {
                Some(d) if !d.is_empty() => format!(
                    " <span class=\"entry-description\">{}</span>",
                    page::html_escape(d)
                ),
                _ => String::new(),
            }
        ));
    }
    out.push_str("</ul>\n");
    out
}

/// A `<section>` per group, each with a heading and its entry list.
fn render_groups(groups: &[(String, Vec<&PublishedPage>)]) -> String {
    let mut out = String::new();
    for (label, entries) in groups {
        out.push_str(&format!(
            "<section class=\"entry-group\">\n<h2>{}</h2>\n",
            page::html_escape(label)
        ));
        out.push_str(&render_entry_list(entries));
        out.push_str("</section>\n");
    }
    out
}

/// Nav links to entries, in the order given.
fn nav_links(entries: &[&PublishedPage]) -> Vec<NavLink> {
    entries
        .iter()
        .map(|p| NavLink {
            href: p.dest_filename.clone(),
            title: p.nav_title.clone().unwrap_or_else(|| p.title.clone()),
        })
        .collect()
}

/// Resolve a `contents`/`part_of` link string to a [`NavLink`] whose href is the
/// target's output `.html` filename and whose title comes from the target's
/// frontmatter or the link text.
///
/// Returns `None` when the target is not part of the current render set (e.g.
/// excluded by audience visibility). Dropping it keeps nav/breadcrumbs limited
/// to pages that actually exist for this audience — without any separate
/// manifest, since `path_to_filename` already is the rendered-page set.
fn resolve_link(
    link_str: &str,
    current_relative: &Path,
    path_to_filename: &HashMap<PathBuf, String>,
    title_map: &HashMap<PathBuf, String>,
    resolver: &Resolver,
) -> Option<NavLink> {
    let link = prov::Link::parse(link_str.trim());
    let key = resolver.key(current_relative, link_str)?;

    // A whole-file node — an attachment's `photo.jpg.yaml` — is collected
    // under the spelling a source has, `photo.jpg.md`, because its metadata
    // travels re-fenced as a Markdown document's would (`plates::collect`
    // swaps an extension prov reads no prose from for the default grammar's).
    // A `contents:` entry names the node by the path on disk, so the lookup
    // makes the same swap.
    let key = if !path_to_filename.contains_key(&key)
        && prov::document::whole_file_format(&key).is_some()
    {
        key.with_extension("md")
    } else {
        key
    };

    let href = path_to_filename.get(&key)?.clone();

    let title = title_map
        .get(&key)
        .cloned()
        .or_else(|| link.label.clone())
        .unwrap_or_else(|| filename_to_title(&key.to_string_lossy()));

    Some(NavLink { href, title })
}

/// What a `contents:`/`part_of:` entry names, answered the way prov answers
/// it.
///
/// A relation entry is written in whatever spelling prov's reference grammar
/// allows — a path relative to the document or to the root, an `id:<id>`
/// that survives a move, the legacy `colophon:` form of it, a `[[Title]]` or
/// bare name that resolves by title or file stem, a `[label](target)` around
/// any of those. prov's [`Graph::resolve_link_with`](prov::Graph) is the one
/// reading of all of them, and this is that resolver over the render set:
/// an id index and a title index filled from the sources' own frontmatter,
/// over a filesystem nothing reads, because everything resolution needs was
/// read when the sources were. Every spelling prov learns arrives here with
/// no code of this crate's, and a spelling the vault's own `prov check`
/// accepts cannot be one the site refuses.
///
/// What it does not know is the workspace's name, so a reference qualified with
/// it (`id:<this workspace>/<id>`) is foreign here and names nothing.
///
/// Read as a path alone, an `id:` entry would name a file called `id:…` that no
/// source has, and the page it points at would land flat at the top of the nav
/// as a one-sided link.
struct Resolver {
    graph: prov::Graph<prov::InMemoryFs, prov::InMemoryIndex>,
    titles: prov::TitleIndex,
    /// Every source this render holds, with its `title` when it declares one —
    /// what a reference in a grouping field may name.
    sources: HashMap<PathBuf, Option<String>>,
}

impl Resolver {
    fn new() -> Self {
        Self {
            graph: prov::Graph::new(
                prov::InMemoryFs::new(),
                PathBuf::new(),
                prov::InMemoryIndex::new(),
                prov::ReadSettings::default(),
            ),
            titles: prov::TitleIndex::new(),
            sources: HashMap::new(),
        }
    }

    /// Register what a source at `key` answers to: its `id`, and — as prov's
    /// own title scan does — its file stem and its `title`.
    fn learn(&mut self, key: &Path, fm: &prov::Mapping) {
        use prov::IndexStore as _;
        if let Some(id) = frontmatter::get_string(fm, "id") {
            self.graph
                .index_mut()
                .register(&prov::Id(id.to_string()), key);
        }
        if let Some(stem) = key.file_stem().and_then(|s| s.to_str()) {
            self.titles.insert(stem, key);
        }
        if let Some(title) = frontmatter::get_string(fm, "title") {
            self.titles.insert(title, key);
        }
        self.sources.insert(
            key.to_path_buf(),
            frontmatter::get_string(fm, "title").map(String::from),
        );
    }

    /// The sanitized source-path key `target`, written in the document at
    /// `doc`, names — or `None` when it names nothing this render can address.
    fn key(&self, doc: &Path, target: &str) -> Option<PathBuf> {
        let link = prov::Link::parse(target.trim());
        match self.graph.resolve_link_with(doc, &link, Some(&self.titles)) {
            prov::Target::Path(path) => Some(PathBuf::from(links::sanitize_rel_path(
                &path.to_string_lossy(),
            ))),
            _ => None,
        }
    }

    /// A grouping key, from the page at `doc`, read as a reference: a link —
    /// `[Grandma](id:rth0001)`, `[[Ruth Harris]]` — to a source this render
    /// holds, as prov's census records a `type: ref` value. Anything else,
    /// including a link to a page this site does not carry, is plain text.
    fn reference(&self, doc: &Path, key: &str) -> Option<Reference> {
        if !key.trim_start().starts_with('[') {
            return None;
        }
        let target = self.key(doc, key)?;
        let title = self.sources.get(&target)?.clone();
        Some(Reference {
            raw: key.to_string(),
            target,
            title,
        })
    }

    /// What a page's group key reads as in the nav: a reference's source by
    /// its title (its file stem, when it has none), as prov labels the group,
    /// or the key itself.
    fn group_label(&self, doc: &Path, key: String) -> String {
        let Some(reference) = self.reference(doc, &key) else {
            return key;
        };
        reference.title.unwrap_or_else(|| {
            reference
                .target
                .file_stem()
                .map_or(key, |s| s.to_string_lossy().into_owned())
        })
    }
}

// ── Filename helpers ─────────────────────────────────────────────────────────

pub use crate::types::output_filename;

/// Where one source publishes: `index.html` for the site's front page, the
/// destination its frontmatter `serve_at:` claims, else [`output_filename`].
///
/// The single rule, so a caller that must know a page's destination before the
/// render — the server, naming the object it will write; the publish client,
/// naming the key it uploads against — asks rather than re-derives. Two
/// derivations of one filename is one filename that will drift, and the drift
/// is a page whose ARK resolves to an object nothing wrote.
pub fn dest_of(source: &SourceDoc) -> String {
    let fm = frontmatter::parse_or_empty(&source.markdown)
        .map(|parsed| parsed.frontmatter)
        .unwrap_or_default();
    dest_for(&source.path, source.is_root, &fm)
}

/// [`dest_of`] for a caller that has already parsed the metadata block.
fn dest_for(path: &str, is_root: bool, fm: &prov::Mapping) -> String {
    // The site's front page is its front door rather than a page with an
    // address of its own, so a `serve_at:` on it has nothing to claim.
    if is_root {
        return "index.html".to_string();
    }
    frontmatter::get_string(fm, "serve_at")
        .and_then(serve_at_dest)
        .unwrap_or_else(|| output_filename(path))
}

/// Convert a filename to a display title (snake/kebab case → Title Case).
fn filename_to_title(filename: &str) -> String {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    humanize_name(stem)
}

/// Turn a machine name into something to show a reader: `family-letters` →
/// `Family Letters`.
///
/// Public because a site's *name* needs the same treatment as a document's
/// filename, and the callers that hold one — the server, which knows a site
/// only by the segment it is served under — are outside this crate. A caller
/// with a real label should pass that instead.
pub fn humanize_name(name: &str) -> String {
    name.split(['_', '-'])
        .filter(|s| !s.is_empty())
        .map(|word| {
            let mut chars: Vec<char> = word.chars().collect();
            if let Some(first) = chars.first_mut() {
                *first = first.to_ascii_uppercase();
            }
            chars.into_iter().collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(path: &str, markdown: &str, is_root: bool) -> SourceDoc {
        SourceDoc {
            path: path.to_string(),
            markdown: markdown.to_string(),
            is_root,
            inbound: Vec::new(),
            outbound: Vec::new(),
        }
    }

    /// [`src`], told who links to it in prose — the shape the collector hands
    /// over for an untyped link.
    fn linked(path: &str, markdown: &str, backlinks: &[&str]) -> SourceDoc {
        SourceDoc {
            inbound: backlinks
                .iter()
                .map(|s| LinkEdge {
                    relation: None,
                    path: (*s).to_string(),
                })
                .collect(),
            ..src(path, markdown, false)
        }
    }

    /// `(relation, path)` pairs as the collector spells them.
    fn edges(pairs: &[(&str, &str)]) -> Vec<LinkEdge> {
        pairs
            .iter()
            .map(|(relation, path)| LinkEdge {
                relation: Some((*relation).to_string()),
                path: (*path).to_string(),
            })
            .collect()
    }

    /// The date chain these tests declare for their own views, written out
    /// here because it is a declaration a vault makes rather than something
    /// this crate knows: the layer that owns a vault's vocabulary names the
    /// same three fields, above this one.
    fn date_grouping(by: &str) -> Expression {
        Expression::parse(&format!("{by}(first(date_of_document, created, updated))"))
            .expect("a date key")
    }

    #[test]
    fn a_page_drawn_alone_is_the_page_drawn_with_the_site() {
        let sources = vec![
            src(
                "index.md",
                "---\ntitle: Home\ncontents:\n  - a.md\n  - b.md\n---\nWelcome.",
                true,
            ),
            src(
                "a.md",
                "---\ntitle: A\npart_of: index.md\n---\n# A\n\nSee [B](b.md).\n\n::page{src=\"b.md\"}\n",
                false,
            ),
            src(
                "b.md",
                "---\ntitle: B\npart_of: index.md\n---\nThe second page.",
                false,
            ),
        ];
        let opts = |draw: Option<HashSet<String>>| SiteOptions {
            header: Some(FrameDoc {
                path: "header.md".into(),
                source: "The site's header.".into(),
            }),
            draw,
            ..SiteOptions::default()
        };
        let whole = render_site(&sources, &opts(None));
        let partial = render_site(&sources, &opts(Some(HashSet::from(["a.md".to_string()]))));
        assert_eq!(partial.pages.len(), whole.pages.len());
        for (p, w) in partial.pages.iter().zip(&whole.pages) {
            assert_eq!(p.dest_filename, w.dest_filename);
            if p.dest_filename == "a.html" {
                assert_eq!(p.html, w.html);
                assert!(p.html.contains("The second page."), "{}", p.html);
                assert!(p.html.contains("site-header"), "{}", p.html);
            } else {
                assert!(p.html.is_empty(), "{} was drawn", p.dest_filename);
            }
        }
    }

    /// A site whose pages reach into each other every way a body can: a link, a
    /// page shown in place, a listing, a header and a shell of the page's own.
    fn woven() -> (Vec<SourceDoc>, SiteOptions) {
        let sources = vec![
            src(
                "a.md",
                "---\ntitle: A\nid: aaa\ncontents:\n  - sub/b.md\n---\n# One\n\nSee [B](sub/b.md).\n\n::page{src=\"sub/b.md\"}\n",
                false,
            ),
            linked(
                "sub/b.md",
                "---\ntitle: B\npart_of: ../a.md\nshell: poster\n---\nThe second page.\n\n:::each{of=entries as=entry}\n- :val[entry.title]\n:::\n",
                &["a.md"],
            ),
            src(
                "c.html",
                "<!doctype html><html><body>Mine</body></html>",
                false,
            ),
        ];
        let opts = SiteOptions {
            site_title: Some("Woven".into()),
            base_url: Some("https://ex.com".into()),
            header: Some(FrameDoc {
                path: "header.md".into(),
                source: "The header of :val[title].".into(),
            }),
            templates: IndexMap::from([(
                "poster".to_string(),
                "<!doctype html><html><head>{{{head}}}</head><body class=\"poster\">{{{content}}}</body></html>"
                    .to_string(),
            )]),
            ..SiteOptions::default()
        };
        (sources, opts)
    }

    /// A reader's site is prepared from metadata and completed as pages are
    /// opened, and each page is still the one the whole render writes — the
    /// synthesized front page too, which has no source to complete.
    #[test]
    fn a_page_of_a_site_prepared_from_metadata_is_the_page_drawn_with_the_site() {
        let (sources, opts) = woven();
        let whole = render_site(&sources, &opts);
        assert!(
            whole.page_shell_errors.is_empty(),
            "{:?}",
            whole.page_shell_errors
        );
        assert!(whole.template_error.is_none());

        let heads: Vec<SourceDoc> = sources
            .iter()
            .map(|s| SourceDoc {
                path: s.path.clone(),
                markdown: s
                    .markdown
                    .match_indices("---\n")
                    .nth(1)
                    .map_or(String::new(), |(at, _)| s.markdown[..at + 4].to_string()),
                is_root: s.is_root,
                inbound: s.inbound.clone(),
                outbound: s.outbound.clone(),
            })
            .collect();
        let mut site = PreparedSite::new(&heads, Cow::Owned(opts));
        for s in &sources {
            assert!(site.set_source(&s.path, &s.markdown));
        }

        assert_eq!(
            whole.pages.len(),
            sources.len() + 1,
            "a front page was made"
        );
        for page in &whole.pages {
            let drawn = site.draw(&page.dest_filename).expect(&page.dest_filename);
            assert_eq!(drawn.page.html, page.html, "{}", page.dest_filename);
            assert_eq!(drawn.page.id, page.id);
            assert_eq!(drawn.template_errors, Vec::<String>::new());
        }
        let html = |dest: &str| site.draw(dest).unwrap().page.html;
        assert!(html("a.html").contains("The second page."));
        assert!(html("sub/b.html").contains("class=\"poster\""));
        assert!(html("c.html").ends_with("Mine</body></html>"));
    }

    #[test]
    fn a_prepared_site_has_only_its_own_pages() {
        let (sources, opts) = woven();
        let mut site = PreparedSite::new(&sources, Cow::Borrowed(&opts));
        assert!(site.draw("nowhere.html").is_none());
        assert!(!site.set_source("nowhere.md", "Nothing."));
    }

    /// A template that will not expand is reported by the page it is in, drawn
    /// alone as it is drawn with the site.
    #[test]
    fn a_page_drawn_alone_reports_its_own_template_errors() {
        let sources = [
            src("index.md", "---\ntitle: Home\n---\nFine.", true),
            src("a.md", "---\ntitle: A\n---\n{{ title }}", false),
        ];
        let opts = SiteOptions::default();
        let whole = render_site(&sources, &opts).body_template_errors;
        assert!(!whole.is_empty());
        let site = PreparedSite::new(&sources, Cow::Borrowed(&opts));
        assert_eq!(site.draw("a.html").unwrap().template_errors, whole);
        assert!(site.draw("index.html").unwrap().template_errors.is_empty());
    }

    #[test]
    fn output_filename_sanitizes_and_sets_html() {
        assert_eq!(output_filename("notes/My Note!.md"), "notes/My Note.html");
        assert_eq!(output_filename("a/b/c.md"), "a/b/c.html");
    }

    /// Every content format lands on `.html`, and a source that is already
    /// `.html` keeps its name rather than gaining a second extension.
    #[test]
    fn output_filename_covers_every_content_format() {
        assert_eq!(output_filename("notes/entry.dj"), "notes/entry.html");
        assert_eq!(output_filename("notes/entry.djot"), "notes/entry.html");
        assert_eq!(
            output_filename("notes/artifact.html"),
            "notes/artifact.html"
        );
        assert_eq!(output_filename("notes/artifact.htm"), "notes/artifact.html");
    }

    /// A folder note — a file named for the directory holding it — is that
    /// directory's index, whatever content format it is written in. The
    /// comparison is against the immediate directory only, and a file with no
    /// directory above it is nobody's note.
    #[test]
    fn output_filename_makes_a_folder_note_its_directorys_index() {
        assert_eq!(output_filename("page/page.md"), "page/index.html");
        assert_eq!(output_filename("page/page.dj"), "page/index.html");
        assert_eq!(output_filename("page/page.djot"), "page/index.html");
        assert_eq!(output_filename("about/about.html"), "about/index.html");
        assert_eq!(
            output_filename("a/physics-121/physics-121.md"),
            "a/physics-121/index.html"
        );

        // `index.md` reaches the same destination by the plain extension swap,
        // which is why it needs no case of its own.
        assert_eq!(output_filename("page/index.md"), "page/index.html");

        // And what is not a folder note.
        assert_eq!(output_filename("notes/page.md"), "notes/page.html");
        assert_eq!(output_filename("page.md"), "page.html");
        assert_eq!(
            output_filename("page/pages.md"),
            "page/pages.html",
            "near is not the same"
        );
    }

    /// The link half, end to end: `dest_for` feeds the rewrite map, so a link
    /// to a folder note lands on the directory's index without anything at the
    /// link site knowing the rule.
    #[test]
    fn a_link_to_a_folder_note_is_rewritten_to_its_directorys_index() {
        let index = "---\ntitle: Home\ncontents:\n  - \"[Page](/page/page.md)\"\n---\nSee [the page](/page/page.md).\n";
        let page = "---\ntitle: Page\npart_of: \"/index.md\"\n---\nBack [home](/index.md).\n";

        let sources = vec![
            src("index.md", index, true),
            src("page/page.md", page, false),
        ];
        let pages = build_pages(&sources, &SiteOptions::default());

        let folder_note = pages.iter().find(|p| p.title == "Page").unwrap();
        assert_eq!(
            folder_note.dest_filename, "page/index.html",
            "the folder note is its directory's index"
        );

        let home = pages.iter().find(|p| p.is_root).unwrap();
        assert!(
            home.rendered_body.contains(r#"href="page/index.html""#),
            "the body link follows the destination: {}",
            home.rendered_body
        );
        assert_eq!(
            home.contents_links[0].href, "page/index.html",
            "and so does the contents entry"
        );

        // And back the other way, rebased for the depth the folder note sits
        // at — one level down, so `../`.
        assert!(
            folder_note
                .rendered_body
                .contains(r#"href="../index.html""#),
            "got {}",
            folder_note.rendered_body
        );
    }

    /// One site, three grammars — the case a vault reaches by importing an
    /// `.html` artifact next to the `.md` note that describes it. Each body is
    /// parsed as what its extension says it is, and the links between them are
    /// rewritten regardless of which format either end is written in.
    #[test]
    fn a_site_may_mix_content_formats() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/note.dj\"\n  - \"/artifact.html\"\n---\nSee [the note](/note.dj).\n";
        let note = "---\ntitle: Note\npart_of: \"/index.md\"\n---\nA _djot_ note with a ==highlight== and a [link](/artifact.html).\n";
        let artifact =
            "---\ntitle: Artifact\npart_of: \"/index.md\"\n---\n<p>Already <em>HTML</em>.</p>\n";

        let sources = vec![
            src("index.md", index, true),
            src("note.dj", note, false),
            src("artifact.html", artifact, false),
        ];
        let pages = build_pages(&sources, &SiteOptions::default());

        let note_page = pages.iter().find(|p| p.title == "Note").unwrap();
        assert!(
            note_page.rendered_body.contains("<em>djot</em>"),
            "djot emphasis is `_x_`, which Markdown would not have italicized: {}",
            note_page.rendered_body
        );
        assert!(
            note_page.rendered_body.contains("highlight-mark"),
            "Diaryx's custom syntax works in djot too: {}",
            note_page.rendered_body
        );
        assert!(
            note_page.rendered_body.contains(r#"href="artifact.html""#),
            "a djot link to an html document is rewritten: {}",
            note_page.rendered_body
        );

        let artifact_page = pages.iter().find(|p| p.title == "Artifact").unwrap();
        assert!(artifact_page.rendered_body.contains("<em>HTML</em>"));

        // The root's link to the `.dj` note resolves to the note's dest page,
        // which a test for `.md` alone would miss.
        let home = pages.iter().find(|p| p.is_root).unwrap();
        assert!(
            home.rendered_body.contains(r#"href="note.html""#),
            "got {}",
            home.rendered_body
        );
        assert_eq!(home.contents_links.len(), 2);
    }

    #[test]
    fn filename_to_title_titlecases() {
        assert_eq!(filename_to_title("hello-world.md"), "Hello World");
        assert_eq!(filename_to_title("my_cool_note.md"), "My Cool Note");
    }

    #[test]
    fn build_pages_derives_graph_and_renders() {
        let index = "---\ntitle: Home\ncontents:\n  - \"[Child](/child.md)\"\n---\nWelcome to :val[title].\n";
        let child = "---\ntitle: Child Page\npart_of: \"/index.md\"\n---\nSee [home](/index.md) and a ==highlight==.\n";

        let sources = vec![src("index.md", index, true), src("child.md", child, false)];
        let pages = build_pages(&sources, &SiteOptions::default());

        let home = pages.iter().find(|p| p.is_root).unwrap();
        let kid = pages.iter().find(|p| !p.is_root).unwrap();

        // dest filenames
        assert_eq!(home.dest_filename, "index.html");
        assert_eq!(kid.dest_filename, "child.html");

        // the value directive resolved against frontmatter
        assert!(home.rendered_body.contains("Welcome to Home."));

        // contents_links resolved to child's html + frontmatter title
        assert_eq!(home.contents_links.len(), 1);
        assert_eq!(home.contents_links[0].href, "child.html");
        assert_eq!(home.contents_links[0].title, "Child Page");

        // parent_link resolves back to index
        let parent = kid.parent_link.as_ref().unwrap();
        assert_eq!(parent.href, "index.html");
        assert_eq!(parent.title, "Home");

        // internal .md link rewritten to .html, and custom syntax expanded
        assert!(kid.rendered_body.contains(r#"href="index.html""#));
        assert!(kid.rendered_body.contains("highlight-mark"));
    }

    #[test]
    fn root_by_workspace_name_and_special_chars_resolve() {
        // Option 1: sources keyed by workspace path; root keeps its real name
        // ("Welcome.md"), not "index". Child links reference workspace paths,
        // including a special character that the dest sanitizer strips.
        let root = "---\ntitle: Home\ncontents:\n  - \"/My Note!.md\"\n---\nHi.\n";
        let note = "---\ntitle: My Note\npart_of: \"/Welcome.md\"\n---\nBody.\n";

        let sources = vec![
            src("Welcome.md", root, true),
            src("My Note.md", note, false), // stored under sanitized workspace path
        ];
        let pages = build_pages(&sources, &SiteOptions::default());

        let home = pages.iter().find(|p| p.is_root).unwrap();
        let note_page = pages.iter().find(|p| !p.is_root).unwrap();

        // Root renders to index.html despite its workspace name.
        assert_eq!(home.dest_filename, "index.html");
        // Child's contents link (with "!") resolves to the sanitized dest + title.
        assert_eq!(home.contents_links.len(), 1);
        assert_eq!(home.contents_links[0].href, "My Note.html");
        assert_eq!(home.contents_links[0].title, "My Note");
        // Child's part_of points at the root by its workspace name → index.html.
        let parent = note_page.parent_link.as_ref().unwrap();
        assert_eq!(parent.href, "index.html");
        assert_eq!(parent.title, "Home");
    }

    /// A `contents:`/`part_of:` entry is read in every spelling prov reads — a
    /// path, an `id:<id>` (what a document keeps across moves, and what diaryx
    /// writes for a page it creates under a section), the legacy `colophon:`
    /// form, a `[[Title]]` alias, a bare file stem — and lands on the page it
    /// names, exactly as a path entry does. With no outline supplied, the nav
    /// is built from these links, and a child its container lists only by id
    /// still nests in the section.
    #[test]
    fn a_relation_entry_resolves_in_every_spelling_prov_reads() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/blog/blog.md\"\n---\nHi.\n";
        let blog = concat!(
            "---\ntitle: Blog\nid: mn1j30r\npart_of: \"/index.md\"\ncontents:\n",
            "  - \"[By path](/blog/by-path.md)\"\n",
            "  - id:9wq31fj\n",
            "  - colophon:k2h7f0a\n",
            "  - \"[[By alias]]\"\n",
            "  - by-stem\n",
            "  - id:elsewhere/zzzzzzz\n",
            "  - id:\n",
            "---\nPosts.\n",
        );
        let by_path = "---\ntitle: By path\nid: x8qqhzx\npart_of: \"/blog/blog.md\"\n---\nBody.\n";
        let by_id = "---\ntitle: By id\nid: 9wq31fj\npart_of: id:mn1j30r\n---\nBody.\n";
        let by_legacy =
            "---\ntitle: By legacy id\nid: k2h7f0a\npart_of: colophon:mn1j30r\n---\nBody.\n";
        let by_alias = "---\ntitle: By alias\npart_of: \"[[Blog]]\"\n---\nBody.\n";
        let by_stem = "---\ntitle: By stem\npart_of: blog\n---\nBody.\n";

        let sources = vec![
            src("index.md", index, true),
            src("blog/blog.md", blog, false),
            src("blog/by-path.md", by_path, false),
            src("blog/by-id.md", by_id, false),
            src("blog/by-legacy.md", by_legacy, false),
            src("blog/by-alias.md", by_alias, false),
            src("blog/by-stem.md", by_stem, false),
        ];
        let pages = build_pages(&sources, &SiteOptions::default());

        let listed = [
            "blog/by-path.html",
            "blog/by-id.html",
            "blog/by-legacy.html",
            "blog/by-alias.html",
            "blog/by-stem.html",
        ];
        let blog = pages.iter().find(|p| p.title == "Blog").unwrap();
        let hrefs: Vec<&str> = blog
            .contents_links
            .iter()
            .map(|l| l.href.as_str())
            .collect();
        assert_eq!(
            hrefs, listed,
            "every spelling resolves; a foreign id and a malformed one name nothing here"
        );
        assert_eq!(
            blog.contents_links[1].title, "By id",
            "titled from the target, as a path entry is"
        );

        for page in pages
            .iter()
            .filter(|p| listed.contains(&p.dest_filename.as_str()))
        {
            let parent = page
                .parent_link
                .as_ref()
                .unwrap_or_else(|| panic!("{}'s part_of resolves too", page.dest_filename));
            assert_eq!(parent.href, "blog/index.html", "{}", page.dest_filename);
        }

        // …and the nav nests every one under the section rather than beside it.
        let tree = crate::nav::build_site_nav_tree(&pages, &[]);
        let home = &tree[0];
        assert_eq!(
            home.children.len(),
            1,
            "only the section hangs off the root: {:?}",
            home.children.iter().map(|n| &n.href).collect::<Vec<_>>()
        );
        let section = &home.children[0];
        assert_eq!(section.href, "blog/index.html");
        let nested: Vec<&str> = section.children.iter().map(|n| n.href.as_str()).collect();
        assert_eq!(nested, listed);

        // The template context reads the same spine: the page's `parent` is
        // the section, not nothing.
        let out = render_site(&sources, &SiteOptions::default());
        let by_id_html = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "blog/by-id.html")
            .unwrap();
        assert!(
            by_id_html.html.contains("blog/index.html"),
            "breadcrumbs reach the section"
        );
    }

    /// Every page says which document it is, so a script on the page can
    /// anchor to the document rather than to the address it was served at.
    #[test]
    fn a_page_carries_its_documents_identifier() {
        let index = "---\ntitle: Home\nid: 1ch2991\n---\nHi.\n";
        let child = "---\ntitle: Child\nid: ajp7eq\n---\nBody.\n";
        let sources = vec![src("index.md", index, true), src("child.md", child, false)];

        let out = render_site(&sources, &SiteOptions::default());
        for page in &out.pages {
            assert!(
                page.html.contains(r#"<link rel="schema.DC""#),
                "{}: the Dublin Core schema is named",
                page.dest_filename
            );
        }
        let child_html = &out
            .pages
            .iter()
            .find(|p| p.dest_filename == "child.html")
            .unwrap()
            .html;
        assert!(child_html.contains(r#"<meta name="DC.identifier" content="id:ajp7eq">"#));
    }

    /// The publisher's own names for the same documents — qualified references,
    /// ARKs — replace the plain one, keyed by source path.
    #[test]
    fn a_publisher_supplies_its_own_identifiers() {
        let child = "---\ntitle: Child\nid: ajp7eq\n---\nBody.\n";
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nHi.\n", true),
            src("child.md", child, false),
        ];
        let mut opts = SiteOptions::default();
        opts.identifiers.insert(
            "child.md".to_string(),
            vec![
                "id:notes/ajp7eq".to_string(),
                "ark:/12345/n9/ajp7eq".to_string(),
            ],
        );

        let out = render_site(&sources, &opts);
        let child_html = &out
            .pages
            .iter()
            .find(|p| p.dest_filename == "child.html")
            .unwrap()
            .html;
        assert!(child_html.contains(r#"<meta name="DC.identifier" content="id:notes/ajp7eq">"#));
        assert!(
            child_html.contains(r#"<meta name="DC.identifier" content="ark:/12345/n9/ajp7eq">"#)
        );
        assert!(!child_html.contains(r#"content="id:ajp7eq""#));

        // The front page said nothing about itself and is named by nobody, so
        // it carries no identifier at all rather than an invented one.
        let home_html = &out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap()
            .html;
        assert!(!home_html.contains("DC.identifier"));
    }

    /// Identity is not SEO: a site with no address, publishing no meta and no
    /// feeds, still says which document each page is.
    #[test]
    fn identity_survives_a_render_with_no_seo() {
        let sources = vec![src(
            "index.md",
            "---\ntitle: Home\nid: 1ch2991\n---\nHi.\n",
            true,
        )];
        let opts = SiteOptions {
            generate_seo: false,
            generate_feeds: false,
            ..SiteOptions::default()
        };

        let out = render_site(&sources, &opts);
        let html = &out.pages[0].html;
        assert!(html.contains(r#"<meta name="DC.identifier" content="id:1ch2991">"#));
        assert!(!html.contains("og:title"), "and still no SEO");
    }

    #[test]
    fn contents_link_to_excluded_page_is_dropped() {
        // The root lists two children, but only one is in the render set (the
        // other was excluded for this audience). Nav/contents must not link to
        // the missing page — that's the source-side cause of the 404 sidebar
        // entries.
        let index = "---\ntitle: Home\ncontents:\n  - \"/public-child.md\"\n  - \"/private-child.md\"\n---\nHi.\n";
        let public_child = "---\ntitle: Public Child\npart_of: \"/index.md\"\n---\nBody.\n";

        let sources = vec![
            src("index.md", index, true),
            src("public-child.md", public_child, false),
        ];
        let pages = build_pages(&sources, &SiteOptions::default());

        let home = pages.iter().find(|p| p.is_root).unwrap();
        assert_eq!(home.contents_links.len(), 1, "excluded child dropped");
        assert_eq!(home.contents_links[0].href, "public-child.html");

        // And the rendered nav reflects only the included child.
        let out = render_site(&sources, &SiteOptions::default());
        let home_html = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert!(home_html.html.contains("public-child.html"));
        assert!(!home_html.html.contains("private-child.html"));
    }

    #[test]
    fn parent_link_to_excluded_page_is_dropped() {
        // A page whose parent was excluded for this audience must not carry a
        // dead breadcrumb/parent link.
        let index = "---\ntitle: Home\n---\nHi.\n";
        let orphan = "---\ntitle: Orphan\npart_of: \"/excluded.md\"\n---\nBody.\n";

        let sources = vec![
            src("index.md", index, true),
            src("orphan.md", orphan, false),
        ];
        let pages = build_pages(&sources, &SiteOptions::default());

        let orphan_page = pages
            .iter()
            .find(|p| p.dest_filename == "orphan.html")
            .unwrap();
        assert!(orphan_page.parent_link.is_none());
    }

    /// A workspace that stamps `made` and `modified` rather than `created` and
    /// `updated` has its pages' dates read from those fields — the names its
    /// own config declares, which the layer holding the workspace passes in.
    #[test]
    fn a_page_reads_its_dates_from_the_fields_its_workspace_stamps() {
        let note = "---\ntitle: Note\nmade: 2026-01-02\nmodified: 2026-03-04\n---\nBody.\n";
        let opts = SiteOptions {
            date_fields: DateFields {
                created: Some("made".into()),
                updated: Some("modified".into()),
            },
            ..SiteOptions::default()
        };

        let pages = build_pages(&[src("index.md", note, true)], &opts);
        assert_eq!(pages[0].created.as_deref(), Some("2026-01-02"));
        assert_eq!(pages[0].updated.as_deref(), Some("2026-03-04"));
    }

    /// The literal names stay the fallback, page by page: a workspace that
    /// declares no stamp reads `created` and `updated`, and a page that
    /// predates the stamp — or comes from a mounted peer that stamps the
    /// literal names — keeps its dates under one that does.
    #[test]
    fn a_page_without_the_stamped_field_falls_back_to_the_literal_name() {
        let note = "---\ntitle: Note\ncreated: 2025-05-06\nupdated: 2025-07-08\n---\nBody.\n";
        for date_fields in [
            DateFields::default(),
            DateFields {
                created: Some("made".into()),
                updated: Some("modified".into()),
            },
        ] {
            let opts = SiteOptions {
                date_fields,
                ..SiteOptions::default()
            };
            let pages = build_pages(&[src("index.md", note, true)], &opts);
            assert_eq!(pages[0].created.as_deref(), Some("2025-05-06"));
            assert_eq!(pages[0].updated.as_deref(), Some("2025-07-08"));
        }
    }

    /// An entry record — what a template's `entries` lists — is dated by the
    /// same chain its page is, so an entry dated only by the stamped field
    /// still carries that date there.
    #[test]
    fn an_entry_record_is_dated_by_its_stamped_field() {
        let opts = SiteOptions {
            date_fields: DateFields {
                created: Some("made".into()),
                updated: None,
            },
            ..SiteOptions::default()
        };
        let index = "---\ntitle: Home\n---\n:::each{of=entries as=entry}\n- :val[entry.title] :val[entry.date]\n:::\n";
        let note = "---\ntitle: Note\nmade: 2026-01-02\n---\nBody.\n";
        let out = render_site(
            &[src("index.md", index, true), src("note.md", note, false)],
            &opts,
        );
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .expect("the front page");
        assert!(home.html.contains("Note 2026-01-02"), "{}", home.html);
    }

    // ── generated index ─────────────────────────────────────────────────────

    fn entry(title: &str, date: &str) -> String {
        format!("---\ntitle: {title}\ndate_of_document: {date}\n---\nBody of {title}.\n")
    }

    /// A grammar the site declared reaches the pages it publishes — the whole
    /// point of [`SiteOptions::syntaxes`], and the one step that is neither
    /// `syntax`'s nor `body`'s to test.
    #[cfg(feature = "syntax-highlighting")]
    #[test]
    fn a_declared_grammar_colours_the_sites_code() {
        let note = "---\ntitle: Note\n---\n```wat\n;; a note\n```\n";
        let mut opts = SiteOptions::default();
        opts.syntaxes.insert(
            ".config/sites/blog/wat.sublime-syntax".to_string(),
            "name: Wat\nfile_extensions: [wat]\nscope: source.wat\ncontexts:\n  main:\n    \
             - match: ';;.*$'\n      scope: comment.line.wat\n"
                .to_string(),
        );

        let out = render_site(&[src("index.md", note, true)], &opts);
        assert!(out.syntax_errors.is_empty(), "{:?}", out.syntax_errors);
        assert!(
            out.pages[0].html.contains("plates-comment"),
            "the site's own grammar did not reach the page: {}",
            out.pages[0].html
        );
    }

    /// And one that will not parse costs the site some colour rather than its
    /// publication — the bargain a broken shell template gets.
    #[cfg(feature = "syntax-highlighting")]
    #[test]
    fn a_broken_declared_grammar_is_reported_not_fatal() {
        let note = "---\ntitle: Note\n---\n```rust\nlet x = 1;\n```\n";
        let mut opts = SiteOptions::default();
        opts.syntaxes.insert(
            ".config/sites/blog/broken.sublime-syntax".to_string(),
            "this: is: not: a grammar".to_string(),
        );

        let out = render_site(&[src("index.md", note, true)], &opts);
        assert_eq!(out.syntax_errors.len(), 1, "{:?}", out.syntax_errors);
        assert!(
            out.syntax_errors[0].contains("broken.sublime-syntax"),
            "names the file: {:?}",
            out.syntax_errors
        );
        assert!(
            out.pages[0].html.contains("plates-storage"),
            "rust still highlights: {}",
            out.pages[0].html
        );
    }

    /// The case per-file audiences create: three entries tagged for a site,
    /// none of them the vault's (private) root. There is no page to promote, so
    /// the render synthesizes one rather than crowning whichever entry sorted
    /// first.
    #[test]
    fn a_rootless_set_gets_a_generated_index() {
        let sources = vec![
            src("mon.md", &entry("Monday", "2026-07-27"), false),
            src("tue.md", &entry("Tuesday", "2026-07-28"), false),
        ];

        let out = render_site(&sources, &SiteOptions::default());

        let index = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .expect("a synthesized index");
        assert!(index.html.contains("mon.html"));
        assert!(index.html.contains("tue.html"));
        assert!(index.id.is_none(), "nothing in the vault to identify");
        assert_eq!(out.pages.len(), 3, "the index plus both entries");
    }

    /// An attachment is a page: its sidecar, collected under a source's
    /// spelling with its metadata re-fenced and no body, renders in the site
    /// frame with the payload embedded by a sibling reference; the parent
    /// that lists it by the path on disk finds it in the nav and its child
    /// list; and the pager walks through it.
    #[test]
    fn an_attachment_renders_as_a_page_its_parent_lists() {
        let sources = vec![
            src(
                "index.md",
                "---\ntitle: Home\ncontents:\n- archive/archive.md\n---\nHome.\n",
                true,
            ),
            src(
                "archive/archive.md",
                "---\ntitle: Archive\npart_of: /index.md\ncontents:\n- attachments/scan.pdf.yaml\n- notes.md\n---\nPapers.\n",
                false,
            ),
            src(
                "archive/attachments/scan.pdf.md",
                "---\ntitle: The Scan\ncontent: scan.pdf\nattachment: true\npart_of: /archive/archive.md\n---\n",
                false,
            ),
            src(
                "archive/notes.md",
                "---\ntitle: Notes\npart_of: /archive/archive.md\n---\nNotes.\n",
                false,
            ),
        ];
        let out = render_site(&sources, &SiteOptions::default());

        let scan = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "archive/attachments/scan.pdf.html")
            .expect("the sidecar is a page");
        assert!(
            scan.html
                .contains(r#"<iframe src="scan.pdf" title="The Scan">"#),
            "the payload is the body: {}",
            scan.html
        );
        assert!(
            scan.html
                .contains(r#"<a href="scan.pdf" download>Download scan.pdf</a>"#),
            "{}",
            scan.html
        );
        assert!(scan.html.contains("<title>The Scan"), "framed like a page");
        // The nav on the parent lists the attachment by its title, at the
        // page's address — not the sidecar's path on disk.
        let archive = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "archive/index.html")
            .unwrap();
        assert!(
            archive
                .html
                .contains(r#"<a href="../archive/attachments/scan.pdf.html" data-source="archive/attachments/scan.pdf.md">The Scan</a>"#),
            "listed by the page that holds it: {}",
            archive.html
        );
        assert!(
            !archive.html.contains("scan.pdf.yaml"),
            "the sidecar's own spelling never reaches the page: {}",
            archive.html
        );
        // The pager walks through it: the attachment's next is its sibling.
        assert!(
            scan.html.contains(r#"rel="next""#) && scan.html.contains("notes.html"),
            "in the reading order: {}",
            scan.html
        );
    }

    /// …but not when the caller is supplying the front page itself. A site
    /// fronted by a covered directory publishes an authored `index.html` that
    /// never passes through this crate, so from here it looks exactly like a
    /// rootless set — and generating one anyway writes it straight over the
    /// page the site was fronted with.
    #[test]
    fn a_supplied_front_page_is_not_generated_over() {
        let sources = vec![
            src("mon.md", &entry("Monday", "2026-07-27"), false),
            src("tue.md", &entry("Tuesday", "2026-07-28"), false),
        ];

        let out = render_site(
            &sources,
            &SiteOptions {
                site_title: Some("Diaryx".to_string()),
                front_page_supplied: true,
                ..SiteOptions::default()
            },
        );

        assert!(
            !out.pages.iter().any(|p| p.dest_filename == "index.html"),
            "the render must leave the site's root key alone"
        );
        assert_eq!(out.pages.len(), 2, "the entries, and nothing invented");
        // The entries still render, still know the site's name, and still link
        // to each other — a supplied front page removes a page, not a site.
        let mon = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "mon.html")
            .expect("the entries still render");
        assert!(mon.html.contains("<title>Monday - Diaryx<"));
    }

    /// A feed is absolute URLs, so a render with no base URL writes none — and
    /// puts no `<link rel="alternate">` on a page pointing at the `feed.xml` it
    /// skipped.
    #[test]
    fn a_site_with_no_base_url_advertises_no_feed() {
        let sources = vec![src("mon.md", &entry("Monday", "2026-07-27"), false)];
        let out = render_site(&sources, &SiteOptions::default());

        assert!(
            !out.assets
                .iter()
                .any(|(n, _)| n == "feed.xml" || n == "rss.xml"),
            "no absolute URL to write them against"
        );
        for page in &out.pages {
            assert!(
                !page.html.contains("rel=\"alternate\""),
                "nor anything to advertise: {}",
                page.dest_filename
            );
        }
    }

    /// A site with no authored root is not named after the index synthesized
    /// for it, which would announce the site as "Index" in every `<title>`, its
    /// `og:site_name` and both feeds.
    #[test]
    fn a_rootless_site_is_not_named_after_its_generated_index() {
        let sources = vec![src("mon.md", &entry("Monday", "2026-07-27"), false)];
        let opts = SiteOptions {
            site_title: Some("Family Letters".to_string()),
            base_url: Some("https://example.test".to_string()),
            ..SiteOptions::default()
        };

        let out = render_site(&sources, &opts);
        let entry_page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "mon.html")
            .unwrap();
        assert!(entry_page.html.contains("<title>Monday - Family Letters<"));
        assert!(
            entry_page
                .html
                .contains(r#"og:site_name" content="Family Letters""#)
        );
        assert!(!entry_page.html.contains("Index"));

        // The generated front page answers to the site's name rather than
        // inventing one, so it does not disagree with the pages under it.
        let index = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert!(index.html.contains("<title>Family Letters</title>"));

        let feed = out
            .assets
            .iter()
            .find(|(n, _)| n == "feed.xml")
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            .unwrap();
        assert!(feed.contains("<title>Family Letters</title>"));
    }

    /// Told nothing, a site is called something about itself rather than about
    /// its front page — and still agrees with its own index.
    #[test]
    fn an_unnamed_rootless_site_falls_back_to_one_word_everywhere() {
        let sources = vec![src("mon.md", &entry("Monday", "2026-07-27"), false)];
        let out = render_site(&sources, &SiteOptions::default());

        let index = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert!(index.html.contains("<title>Site</title>"));
        let entry_page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "mon.html")
            .unwrap();
        assert!(entry_page.html.contains("<title>Monday - Site<"));
    }

    /// An authored root names the site.
    #[test]
    fn an_authored_root_still_names_the_site() {
        let root = "---\ntitle: Home\n---\nHand written.\n";
        let sources = vec![
            src("index.md", root, true),
            src("mon.md", &entry("Monday", "2026-07-27"), false),
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let entry_page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "mon.html")
            .unwrap();
        assert!(entry_page.html.contains("<title>Monday - Home<"));
    }

    #[test]
    fn humanize_name_title_cases_a_machine_name() {
        assert_eq!(humanize_name("family-letters"), "Family Letters");
        assert_eq!(humanize_name("blog"), "Blog");
    }

    /// An authored index is left alone — synthesis is the fallback, not the rule.
    #[test]
    fn an_authored_index_is_not_replaced() {
        let root = "---\ntitle: Home\n---\nHand written.\n";
        let sources = vec![
            src("index.md", root, true),
            src("mon.md", &entry("Monday", "2026-07-27"), false),
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let index = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert!(index.html.contains("Hand written."));
        assert_eq!(out.pages.len(), 2);
    }

    /// A dated arrangement groups by the grain and puts the newest group first —
    /// the ordering a journal wants when hierarchy is not what organizes it.
    #[test]
    fn a_dated_arrangement_groups_newest_first() {
        let sources = vec![
            src("old.md", &entry("Old", "2024-01-02"), false),
            src("new.md", &entry("New", "2026-07-27"), false),
            src("mid.md", &entry("Mid", "2025-05-05"), false),
        ];
        let opts = SiteOptions {
            arrangement: Arrangement::Grouped(date_grouping("year")),
            ..SiteOptions::default()
        };

        let pages = build_pages(&sources, &opts);
        let index = synthesize_index(&pages, &opts);

        let order: Vec<&str> = index
            .contents_links
            .iter()
            .map(|l| l.href.as_str())
            .collect();
        assert_eq!(order, ["new.html", "mid.html", "old.html"]);

        let y26 = index.rendered_body.find("2026").expect("a 2026 heading");
        let y25 = index.rendered_body.find("2025").expect("a 2025 heading");
        let y24 = index.rendered_body.find("2024").expect("a 2024 heading");
        assert!(y26 < y25 && y25 < y24, "groups run newest to oldest");
    }

    /// Month grain cuts the same ISO prefix the app's lens does.
    #[test]
    fn a_month_grain_cuts_to_the_month() {
        let sources = vec![
            src("a.md", &entry("A", "2026-07-27"), false),
            src("b.md", &entry("B", "2026-08-01"), false),
        ];
        let opts = SiteOptions {
            arrangement: Arrangement::Grouped(date_grouping("month")),
            ..SiteOptions::default()
        };
        let index = synthesize_index(&build_pages(&sources, &opts), &opts);
        assert!(index.rendered_body.contains("2026-08"));
        assert!(index.rendered_body.contains("2026-07"));
    }

    /// A field arrangement groups by the field's values, accepting both the
    /// scalar and the list spelling, and files a document under each value it
    /// carries.
    #[test]
    fn a_field_arrangement_groups_by_value() {
        let scalar = "---\ntitle: Lunch\npeople: Nan\n---\nBody.\n";
        let list = "---\ntitle: Trip\npeople:\n  - Nan\n  - Grandpa\n---\nBody.\n";
        let sources = vec![src("lunch.md", scalar, false), src("trip.md", list, false)];
        let opts = SiteOptions {
            arrangement: Arrangement::Grouped(Expression::parse("people").unwrap()),
            ..SiteOptions::default()
        };

        let pages = build_pages(&sources, &opts);
        assert_eq!(
            pages
                .iter()
                .find(|p| p.title == "Lunch")
                .unwrap()
                .group_keys,
            vec!["Nan".to_string()],
            "a scalar field value groups like a one-element list"
        );

        let index = synthesize_index(&pages, &opts);
        assert!(index.rendered_body.contains(r#"<h2 id="grandpa">Grandpa "#));
        assert!(index.rendered_body.contains(r#"<h2 id="nan">Nan "#));
        // The trip is filed under both people it names.
        let trips = index.rendered_body.matches("trip.html").count();
        assert_eq!(trips, 2, "one entry per group it belongs to");
    }

    /// A page carrying nothing to group by lands in a bucket rather than being
    /// dropped: an entry missing its date must still be reachable.
    #[test]
    fn an_entry_with_no_grouping_value_is_still_listed() {
        let sources = vec![
            src("dated.md", &entry("Dated", "2026-07-27"), false),
            src("undated.md", "---\ntitle: Undated\n---\nBody.\n", false),
        ];
        let opts = SiteOptions {
            arrangement: Arrangement::Grouped(date_grouping("year")),
            ..SiteOptions::default()
        };
        let index = synthesize_index(&build_pages(&sources, &opts), &opts);
        assert!(index.rendered_body.contains("undated.html"));
        assert!(index.rendered_body.contains(UNGROUPED));
    }

    /// The generated index lists the entries; syndicating it as well would put
    /// a copy of the whole site at the top of every reader.
    #[test]
    fn a_generated_index_stays_out_of_the_feed() {
        let sources = vec![src("mon.md", &entry("Monday", "2026-07-27"), false)];
        let opts = SiteOptions {
            base_url: Some("https://example.test".to_string()),
            ..SiteOptions::default()
        };
        let index = synthesize_index(&build_pages(&sources, &opts), &opts);
        assert!(index.hide_from_feed);

        let out = render_site(&sources, &opts);
        let feed = out
            .assets
            .iter()
            .find(|(n, _)| n == "feed.xml")
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            .expect("a feed");
        assert!(feed.contains("mon.html"));
        assert!(!feed.contains("index.html"), "the index is not an entry");
    }

    /// Under a containment arrangement the generated index lists the forest
    /// roots and lets hierarchy show the rest — it does not flatten a vault
    /// that still has a shape.
    #[test]
    fn a_containment_index_lists_the_forest_roots() {
        let parent_doc = "---\ntitle: Daily\ncontents:\n  - \"/mon.md\"\n---\nBody.\n";
        let child = "---\ntitle: Monday\npart_of: \"/daily.md\"\n---\nBody.\n";
        let loose = "---\ntitle: Loose\n---\nBody.\n";
        let sources = vec![
            src("daily.md", parent_doc, false),
            src("mon.md", child, false),
            src("loose.md", loose, false),
        ];

        let opts = SiteOptions::default();
        let index = synthesize_index(&build_pages(&sources, &opts), &opts);

        let listed: Vec<&str> = index
            .contents_links
            .iter()
            .map(|l| l.href.as_str())
            .collect();
        assert_eq!(
            listed,
            ["daily.html", "loose.html"],
            "the nested child is reached through its parent, not listed twice"
        );

        // And the rendered nav nests the child under its parent.
        let out = render_site(&sources, &opts);
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert!(home.html.contains("mon.html"), "still reachable in nav");
    }

    // ── Shell template, layout, per-page assets ─────────────────────────────

    /// A shell template replaces the built-in document. The slots it fills are
    /// the ones the built-in one fills, so nothing about the page is invisible
    /// to it — including the nav, which the entries still appear in.
    #[test]
    fn a_template_replaces_the_built_in_shell() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/child.md\"\n---\nHi.\n";
        let child = "---\ntitle: Child\npart_of: \"/index.md\"\n---\nKid.\n";
        let sources = vec![src("index.md", index, true), src("child.md", child, false)];

        let out = render_site(
            &sources,
            &SiteOptions {
                template: Some(
                    "<!DOCTYPE html>\n<html lang=\"{{lang}}\"><head><title>{{document_title}}</title>{{{head}}}</head>\
                     <body class=\"{{body_class}}\">{{{site_nav}}}<article>{{{content}}}</article>{{{scripts}}}</body></html>"
                        .to_string(),
                ),
                lang: "cy".to_string(),
                ..SiteOptions::default()
            },
        );

        assert!(out.template_error.is_none(), "{:?}", out.template_error);
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert!(home.html.contains(r#"<html lang="cy">"#));
        assert!(
            home.html.contains("<title>Home</title>"),
            "got {}",
            home.html
        );
        assert!(home.html.contains(r#"<body class="has-site-nav">"#));
        assert!(home.html.contains("child.html"), "the nav is still there");
        assert!(
            !home.html.contains(r#"<div class="site-content">"#),
            "and the built-in furniture the template did not ask for is not"
        );
    }

    /// A theme that will not compile costs the site its design, not its
    /// publication — and says why.
    #[test]
    fn a_broken_template_falls_back_and_reports_itself() {
        let sources = vec![src("index.md", "---\ntitle: Home\n---\nHi.\n", true)];
        let out = render_site(
            &sources,
            &SiteOptions {
                template: Some("<html>{{contnet}}</html>".to_string()),
                ..SiteOptions::default()
            },
        );

        let error = out.template_error.expect("the reason it was ignored");
        assert!(error.contains("unknown shell slot `contnet`"), "{error}");
        assert!(
            out.pages[0].html.contains(r#"<div class="site-content">"#),
            "the built-in shell"
        );
    }

    /// `layout: bare` is a page that carries its own design. It still belongs to
    /// the site — nav, sitemap and feeds all know it — it just is not wearing
    /// the site's frame.
    #[test]
    fn a_bare_page_keeps_its_place_in_the_site() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/poster.md\"\n---\nHi.\n";
        let poster = "---\ntitle: Poster\npart_of: \"/index.md\"\nlayout: bare\nstyles:\n  - \"/assets/poster.css\"\n---\nArt.\n";
        let sources = vec![
            src("index.md", index, true),
            src("poster.md", poster, false),
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let bare = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "poster.html")
            .unwrap();
        assert!(bare.html.starts_with("<!DOCTYPE html>"));
        assert!(bare.html.contains(r#"href="assets/poster.css""#));
        assert!(!bare.html.contains("site-nav"), "no frame: {}", bare.html);
        assert!(!bare.html.contains("style.css"), "no site stylesheet");

        // …and the site still lists it.
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert!(home.html.contains("poster.html"));
    }

    /// A page's `font:` and `size:` reach its head as the two properties the
    /// stylesheet reads, the size as a ratio of the default body; a page that
    /// names neither carries nothing; and a `layout:` that is a paper is not one
    /// of this crate's shells, so the page still wears the site's.
    #[test]
    fn a_page_says_how_its_body_is_set() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/letter.md\"\n---\nHi.\n";
        let letter = "---\ntitle: Letter\npart_of: \"/index.md\"\nfont: Serif\nsize: 12\nlayout: a4\ncolumns: 2\n---\nDear you.\n";
        let sources = vec![
            src("index.md", index, true),
            src("letter.md", letter, false),
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let page = |dest: &str| out.pages.iter().find(|p| p.dest_filename == dest).unwrap();

        let letter = page("letter.html");
        assert!(
            letter.html.contains("--doc-scale: 0.75;"),
            "{}",
            letter.html
        );
        assert!(
            letter.html.contains("--doc-font: \"Georgia\""),
            "{}",
            letter.html
        );
        assert!(
            letter.html.contains(r#"<div class="site-content">"#),
            "the site shell"
        );
        let head = &letter.html[..letter.html.find("</head>").unwrap()];
        assert!(head.contains("<style>:root {"), "in the head: {head}");

        let home = page("index.html");
        assert!(!home.html.contains("--doc-"), "{}", home.html);
    }

    /// `layout: verbatim` publishes the body unread. Asserted as an equality
    /// over a whole document rather than a handful of `contains`, because the
    /// promise is about *bytes*: everything twig would change on the way through
    /// — attribute order, void-tag spelling, entity normalization, the exact
    /// whitespace of an inline `<script>` — is a difference this test exists to
    /// catch and no substring assertion can see.
    #[test]
    fn a_verbatim_page_is_published_byte_for_byte() {
        // Every shape the pipeline would otherwise touch: a `{{handlebars}}`
        // expression, a `.md` link, a vault-root-absolute asset path, an
        // `==highlight==`, an `![embed](x.html)`, a script full of braces and
        // angle brackets, an unclosed void tag, and single-quoted attributes.
        let mut body = String::from(
            "<!doctype html>\n\
             <html lang=\"en\" data-theme='dark'>\n\
             <head>\n\
             <meta charset=utf-8>\n\
             <title>Diaryx — {{ not a template }}</title>\n\
             <style>.a{color:red}.b{color:blue}</style>\n\
             </head>\n\
             <body>\n\
             <img src=\"/img/hero.png\" alt=\"a ==highlight== and ![an](embed.html)\">\n\
             <a href=\"/about.md\">about</a>\n\
             <script>if (a<b && c>d) { f({x: 1}); }</script>\n",
        );
        for i in 0..400 {
            body.push_str(&format!(
                "<p class='row' data-i={i}>Line {i} &amp; more<br>\n"
            ));
        }
        body.push_str("</body>\n</html>\n");

        let source = format!("---\ntitle: Front\nlayout: verbatim\n---\n{body}");
        let sources = vec![src("index.md", &source, true)];
        let out = render_site(&sources, &SiteOptions::default());

        let page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert_eq!(page.html, body, "the body is the file");
    }

    /// A verbatim page is still a page: the site knows it, links to it, and
    /// syndicates it exactly as it would any other. `verbatim` is a statement
    /// about the bytes, not about membership.
    #[test]
    fn a_verbatim_page_keeps_its_place_in_the_site() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/landing.md\"\n---\nHi.\n";
        let landing =
            "---\ntitle: Landing\npart_of: \"/index.md\"\nlayout: verbatim\n---\n<h1>Hi</h1>\n";
        let sources = vec![
            src("index.md", index, true),
            src("landing.md", landing, false),
        ];

        let opts = SiteOptions {
            base_url: Some("https://example.test".to_string()),
            ..SiteOptions::default()
        };
        let out = render_site(&sources, &opts);

        let landing_page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "landing.html")
            .unwrap();
        assert_eq!(landing_page.html, "<h1>Hi</h1>\n");

        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert!(home.html.contains("landing.html"), "listed in the nav");

        let sitemap = out
            .assets
            .iter()
            .find(|(n, _)| n == "sitemap.xml")
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            .expect("a sitemap");
        assert!(sitemap.contains("landing.html"));
    }

    /// `styles:`/`scripts:` are asset references like any other: written from
    /// the vault root or relative to the document, and resolved to one path
    /// below the site root — then rebased to the depth of each page that names
    /// them, so a nested entry and the front page point at the same file.
    #[test]
    fn page_assets_resolve_and_rebase_like_attachments() {
        let front = "---\ntitle: Home\nstyles:\n  - \"/assets/site.css\"\nscripts:\n  - \"assets/site.js\"\n---\nHi.\n";
        let deep = "---\ntitle: Deep\nstyles:\n  - \"../assets/site.css\"\n---\nBody.\n";
        let sources = vec![
            src("index.md", front, true),
            src("notes/deep.md", deep, false),
        ];

        let out = render_site(&sources, &SiteOptions::default());

        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert_eq!(home.styles, vec!["assets/site.css".to_string()]);
        assert_eq!(home.scripts, vec!["assets/site.js".to_string()]);
        assert!(
            home.html
                .contains(r#"<link rel="stylesheet" href="assets/site.css">"#)
        );
        assert!(
            home.html
                .contains(r#"<script defer src="assets/site.js"></script>"#)
        );

        let deep_page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "notes/deep.html")
            .unwrap();
        assert_eq!(
            deep_page.styles,
            vec!["assets/site.css".to_string()],
            "one file, however the document spelled its way to it"
        );
        assert!(
            deep_page
                .html
                .contains(r#"<link rel="stylesheet" href="../assets/site.css">"#),
            "rebased to the page's own depth: {}",
            deep_page.html
        );
    }

    // ── `serve_at` ──────────────────────────────────────────────────────────

    /// The normalizations, one by one: a leading `/` is required, `.html` is
    /// implied, components are sanitized, and nothing reaches above the site
    /// root.
    #[test]
    fn serve_at_normalizes_a_site_root_claim() {
        assert_eq!(serve_at_dest("/privacy"), Some("privacy.html".to_string()));
        assert_eq!(
            serve_at_dest("/privacy.html"),
            Some("privacy.html".to_string()),
            "the two spellings are one claim"
        );
        assert_eq!(
            serve_at_dest("  /legal/privacy  "),
            Some("legal/privacy.html".to_string())
        );
        assert_eq!(
            serve_at_dest("/My Page!"),
            Some("My Page.html".to_string()),
            "sanitized like every other published path"
        );
        assert_eq!(
            serve_at_dest("/../../etc/passwd"),
            Some("etc/passwd.html".to_string()),
            "there is nothing above a site's root to reach"
        );
        // Not a claim at all.
        assert_eq!(serve_at_dest("privacy.html"), None, "must be site-absolute");
        assert_eq!(serve_at_dest("/"), None);
        assert_eq!(serve_at_dest(""), None);
    }

    /// A document declaring `serve_at:` publishes where it says, and everything
    /// downstream follows it: the nav, the body links that point at it, the
    /// sitemap.
    #[test]
    fn a_serve_at_page_publishes_where_it_claims() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/docs/privacy.md\"\n---\nSee [the policy](/docs/privacy.md).\n";
        let privacy =
            "---\ntitle: Privacy\npart_of: \"/index.md\"\nserve_at: /privacy\n---\nThe policy.\n";
        let sources = vec![
            src("index.md", index, true),
            src("docs/privacy.md", privacy, false),
        ];

        let opts = SiteOptions {
            base_url: Some("https://example.test".to_string()),
            ..SiteOptions::default()
        };
        let pages = build_pages(&sources, &opts);
        let page = pages.iter().find(|p| p.title == "Privacy").unwrap();
        assert_eq!(page.dest_filename, "privacy.html");

        let home = pages.iter().find(|p| p.is_root).unwrap();
        assert_eq!(home.contents_links[0].href, "privacy.html");
        assert!(
            home.rendered_body.contains(r#"href="privacy.html""#),
            "a body link follows the claim: {}",
            home.rendered_body
        );

        let out = render_site(&sources, &opts);
        assert!(
            out.pages.iter().any(|p| p.dest_filename == "privacy.html"),
            "the rendered page is written at the claimed key"
        );
        let sitemap = out
            .assets
            .iter()
            .find(|(n, _)| n == "sitemap.xml")
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            .unwrap();
        assert!(sitemap.contains("privacy.html"));
        assert!(!sitemap.contains("docs/privacy.html"));
    }

    /// A claim is site-root-absolute, so a page at depth linking to it gets a
    /// path back up to the root — not one relative to where the target's
    /// *source* sits.
    #[test]
    fn a_link_from_depth_to_a_serve_at_page_is_rebased() {
        let index = "---\ntitle: Home\n---\nHi.\n";
        let about =
            "---\ntitle: About\npart_of: \"/index.md\"\n---\nSee [privacy](../docs/privacy.md).\n";
        let privacy = "---\ntitle: Privacy\nserve_at: /privacy.html\n---\nThe policy.\n";
        let sources = vec![
            src("index.md", index, true),
            src("about/index.md", about, false),
            src("docs/privacy.md", privacy, false),
        ];

        let pages = build_pages(&sources, &SiteOptions::default());
        let about_page = pages.iter().find(|p| p.title == "About").unwrap();
        assert_eq!(about_page.dest_filename, "about/index.html");
        assert!(
            about_page
                .rendered_body
                .contains(r#"href="../privacy.html""#),
            "got {}",
            about_page.rendered_body
        );
    }

    /// The site's index is `index.html` by definition — it is the front door,
    /// not a page with an address — so a `serve_at:` on it claims nothing.
    #[test]
    fn the_site_index_ignores_serve_at() {
        let index = "---\ntitle: Home\nserve_at: /home.html\n---\nHi.\n";
        let sources = vec![src("index.md", index, true)];

        let pages = build_pages(&sources, &SiteOptions::default());
        assert_eq!(pages[0].dest_filename, "index.html");
        assert_eq!(dest_of(&sources[0]), "index.html");
    }

    /// [`dest_of`] is the rule the render applies, asked before the render —
    /// which is the only reason it is public.
    #[test]
    fn dest_of_answers_for_a_source_the_way_the_render_will() {
        let claimed = src(
            "docs/privacy.md",
            "---\ntitle: Privacy\nserve_at: /privacy\n---\nBody.\n",
            false,
        );
        let plain = src("docs/note.md", "---\ntitle: Note\n---\nBody.\n", false);
        assert_eq!(dest_of(&claimed), "privacy.html");
        assert_eq!(dest_of(&plain), "docs/note.html");

        let pages = build_pages(&[claimed, plain], &SiteOptions::default());
        assert_eq!(pages[0].dest_filename, "privacy.html");
        assert_eq!(pages[1].dest_filename, "docs/note.html");
    }

    // ── per-page `shell:` ───────────────────────────────────────────────────

    fn templates(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    const POSTER: &str = "<!DOCTYPE html><html lang=\"{{lang}}\"><head><title>{{document_title}}</title>\
         {{{head}}}</head><body class=\"poster\">{{{content}}}</body></html>";

    /// A page naming a shell wears it; the rest of the site keeps its own.
    #[test]
    fn a_page_may_name_its_own_shell() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/poster.md\"\n---\nHi.\n";
        let poster =
            "---\ntitle: Poster\npart_of: \"/index.md\"\nshell: themes/poster.html\n---\nArt.\n";
        let sources = vec![
            src("index.md", index, true),
            src("poster.md", poster, false),
        ];

        let out = render_site(
            &sources,
            &SiteOptions {
                template: Some(
                    "<!DOCTYPE html><html><body class=\"site\">{{{content}}}</body></html>"
                        .to_string(),
                ),
                templates: templates(&[("themes/poster.html", POSTER)]),
                ..SiteOptions::default()
            },
        );

        assert!(out.template_error.is_none());
        assert!(
            out.page_shell_errors.is_empty(),
            "{:?}",
            out.page_shell_errors
        );

        let page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "poster.html")
            .unwrap();
        assert!(
            page.html.contains(r#"<body class="poster">"#),
            "{}",
            page.html
        );
        assert!(page.html.contains("<title>Poster - Home</title>"));

        // …and the site's own shell is untouched by the page that opted out.
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert!(home.html.contains(r#"<body class="site">"#));
    }

    /// A page naming a shell the site does not carry falls back to the site's
    /// and says so — the bargain a broken site template already gets.
    #[test]
    fn a_missing_page_shell_falls_back_and_reports_itself() {
        let poster = "---\ntitle: Poster\nshell: themes/gone.html\n---\nArt.\n";
        let sources = vec![src("poster.md", poster, false)];

        let out = render_site(
            &sources,
            &SiteOptions {
                template: Some(
                    "<!DOCTYPE html><html><body class=\"site\">{{{content}}}</body></html>"
                        .to_string(),
                ),
                ..SiteOptions::default()
            },
        );

        assert_eq!(out.page_shell_errors.len(), 1);
        let report = &out.page_shell_errors[0];
        assert!(report.contains("poster.md"), "{report}");
        assert!(report.contains("themes/gone.html"), "{report}");
        let page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "poster.html")
            .unwrap();
        assert!(page.html.contains(r#"<body class="site">"#));
    }

    /// A page shell that will not compile costs that page its design, not the
    /// site's publication — and is reported once however many pages named it.
    #[test]
    fn a_broken_page_shell_is_reported_once_for_the_shell() {
        let one = "---\ntitle: One\nshell: themes/poster.html\n---\nA.\n";
        let two = "---\ntitle: Two\nshell: themes/poster.html\n---\nB.\n";
        let sources = vec![src("one.md", one, false), src("two.md", two, false)];

        let out = render_site(
            &sources,
            &SiteOptions {
                templates: templates(&[("themes/poster.html", "<html>{{contnet}}</html>")]),
                ..SiteOptions::default()
            },
        );

        assert_eq!(
            out.page_shell_errors.len(),
            1,
            "one broken template is one report: {:?}",
            out.page_shell_errors
        );
        assert!(
            out.page_shell_errors[0].contains("unknown shell slot `contnet`"),
            "{:?}",
            out.page_shell_errors
        );
        assert!(out.template_error.is_none(), "the site's shell is fine");
        for page in &out.pages {
            assert!(
                page.html.contains(r#"<div class="site-content">"#),
                "the built-in shell"
            );
        }
    }

    /// The site's own shell keeps its own error channel, and a page's failure
    /// does not appear in it.
    #[test]
    fn a_page_shell_does_not_disturb_the_site_shells_report() {
        let sources = vec![src(
            "poster.md",
            "---\ntitle: Poster\nshell: themes/gone.html\n---\nArt.\n",
            false,
        )];
        let out = render_site(
            &sources,
            &SiteOptions {
                template: Some("<html>{{contnet}}</html>".to_string()),
                ..SiteOptions::default()
            },
        );
        assert!(
            out.template_error
                .as_deref()
                .is_some_and(|e| e.contains("unknown shell slot")),
            "{:?}",
            out.template_error
        );
        assert_eq!(out.page_shell_errors.len(), 1);
    }

    /// `bare` and `verbatim` carry their own frame, so a `shell:` on one of
    /// them applies to nothing — and is not reported as missing either.
    #[test]
    fn a_bare_or_verbatim_page_takes_no_page_shell() {
        let bare = "---\ntitle: Bare\nlayout: bare\nshell: themes/gone.html\n---\nArt.\n";
        let verbatim =
            "---\ntitle: Verbatim\nlayout: verbatim\nshell: themes/poster.html\n---\n<h1>Hi</h1>\n";
        let sources = vec![
            src("bare.md", bare, false),
            src("verbatim.md", verbatim, false),
        ];

        let out = render_site(
            &sources,
            &SiteOptions {
                templates: templates(&[("themes/poster.html", POSTER)]),
                ..SiteOptions::default()
            },
        );

        assert!(
            out.page_shell_errors.is_empty(),
            "nothing was going to wear it: {:?}",
            out.page_shell_errors
        );
        let verbatim_page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "verbatim.html")
            .unwrap();
        assert_eq!(verbatim_page.html, "<h1>Hi</h1>\n");
        let bare_page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "bare.html")
            .unwrap();
        assert!(!bare_page.html.contains("class=\"poster\""));
    }

    /// A page shell and a `serve_at:` on the same document are independent
    /// claims, and both hold.
    #[test]
    fn a_page_may_claim_a_shell_and_a_destination_at_once() {
        let poster =
            "---\ntitle: Poster\nserve_at: /poster\nshell: themes/poster.html\n---\nArt.\n";
        let sources = vec![src("deep/nested/poster.md", poster, false)];

        let out = render_site(
            &sources,
            &SiteOptions {
                templates: templates(&[("themes/poster.html", POSTER)]),
                ..SiteOptions::default()
            },
        );

        let page = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "poster.html")
            .expect("the claimed destination");
        assert!(page.html.contains(r#"<body class="poster">"#));
    }

    // ── per-page `lang:` ────────────────────────────────────────────────────

    /// The language a document is in is a fact about the document, so the site's
    /// tag is a default rather than an answer — and a page that says otherwise
    /// is published in what it said, without disturbing the pages that did not.
    #[test]
    fn a_page_may_declare_its_own_language() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/letter.md\"\n---\nHi.\n";
        let letter = "---\ntitle: Letter\npart_of: \"/index.md\"\nlang: '  cy  '\n---\nBore da.\n";
        let sources = vec![
            src("index.md", index, true),
            src("letter.md", letter, false),
        ];

        let out = render_site(
            &sources,
            &SiteOptions {
                lang: "en".to_string(),
                ..SiteOptions::default()
            },
        );

        let page = |name: &str| {
            out.pages
                .iter()
                .find(|p| p.dest_filename == name)
                .unwrap()
                .html
                .clone()
        };
        assert!(page("letter.html").contains(r#"<html lang="cy">"#));
        assert!(
            page("index.html").contains(r#"<html lang="en">"#),
            "and the site's own tag is untouched by the page that declared one"
        );
    }

    /// `lang:` with nothing after it is a key left in place, not a claim that
    /// the page is in no language at all — which is what `<html lang="">` says.
    #[test]
    fn a_blank_page_language_reads_as_absent() {
        let sources = vec![src(
            "index.md",
            "---\ntitle: Home\nlang: '   '\n---\nHi.\n",
            true,
        )];

        let out = render_site(
            &sources,
            &SiteOptions {
                lang: "en".to_string(),
                ..SiteOptions::default()
            },
        );

        assert!(out.pages[0].html.contains(r#"<html lang="en">"#));
    }

    /// A synthesized index has no frontmatter to declare one, and nothing to
    /// inherit from either: it is the site speaking about itself.
    #[test]
    fn a_synthesized_index_keeps_the_sites_language() {
        let sources = vec![src(
            "letter.md",
            "---\ntitle: Letter\nlang: cy\n---\nBore da.\n",
            false,
        )];

        let out = render_site(
            &sources,
            &SiteOptions {
                lang: "en".to_string(),
                ..SiteOptions::default()
            },
        );

        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .expect("a synthesized front page");
        assert!(home.html.contains(r#"<html lang="en">"#), "{}", home.html);
    }

    #[test]
    fn render_site_produces_pages_nav_and_assets() {
        let index = "---\ntitle: Home\ncontents:\n  - \"[Child](/child.md)\"\n---\nHi.\n";
        let child = "---\ntitle: Child\npart_of: \"/index.md\"\n---\nKid.\n";
        let sources = vec![src("index.md", index, true), src("child.md", child, false)];

        let out = render_site(&sources, &SiteOptions::default());

        assert_eq!(out.pages.len(), 2);
        // index page carries the site nav with a link to the child
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert!(home.html.contains("site-nav"));
        assert!(home.html.contains("child.html"));
        assert!(home.html.contains("<!DOCTYPE html>"));

        // assets include the stylesheet
        assert!(out.assets.iter().any(|(n, _)| n == "style.css"));
    }

    /// The whole point of widening the context: a page can list the other
    /// pages, which is the thing no amount of template *engine* could fix.
    #[test]
    fn a_page_can_list_the_sites_entries() {
        let index =
            "---\ntitle: Home\n---\n:::each{of=entries as=e}\n- [:val[e.title]]({{e.href}})\n:::\n";
        let sources = vec![
            src("index.md", index, true),
            src("a.md", "---\ntitle: Alpha\n---\nA.\n", false),
            src("b.md", "---\ntitle: Beta\n---\nB.\n", false),
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();

        let content = &home.html[home.html.find(r#"<div class="content">"#).unwrap()..];
        assert!(
            content.contains(r#"<li><a href="a.html">Alpha</a></li>"#),
            "the link survives the rewrite: {content}"
        );
        assert!(home.html.contains("Beta"), "got {}", home.html);
        assert!(
            out.body_template_errors.is_empty(),
            "{:?}",
            out.body_template_errors
        );
    }

    /// A hero's heading is anchored and a ledger's link is rewritten like any
    /// other: the chrome is rendered before the page's passes, not after.
    #[test]
    fn chrome_directives_go_through_the_page_passes() {
        let index = "---\ntitle: Home\n---\n:::hero[Eyebrow]\n# Big title\n\nSee [Alpha](a.md).\n:::\n\n:::ledger\n- **Next** [Alpha](a.md)\n:::\n";
        let sources = vec![
            src("index.md", index, true),
            src("a.md", "---\ntitle: Alpha\n---\nA.\n", false),
        ];
        let out = render_site(&sources, &SiteOptions::default());
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        let html = &home.html;
        assert!(html.contains(r#"<section class="hero">"#), "{html}");
        assert!(html.contains(r#"<h1 id="big-title">"#), "{html}");
        assert!(
            html.contains(r#"<p class="lede">See <a href="a.html">Alpha</a>.</p>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<span class="val"><a href="a.html">Alpha</a></span>"#),
            "{html}"
        );
    }

    /// A listing can dress each entry in its own colour: the entry carries
    /// the word, the attribute carries it to the element, and the element is
    /// what a stylesheet sees.
    #[test]
    fn a_page_can_dress_each_child_in_its_color() {
        let index = "---\ntitle: Home\ncontents:\n- '[Lake](lake.md)'\n- '[Kitchen](kitchen.md)'\n---\n\
                     :::each{of=children as=book}\n\
                     :::article{class=\"cover tone-{{book.color}}\"}\n\
                     [:val[book.title]]({{book.href}})\n\
                     :::\n\
                     :::\n";
        let sources = vec![
            src("index.md", index, true),
            src("lake.md", "---\ntitle: Lake\ncolor: blue\n---\nA.\n", false),
            src(
                "kitchen.md",
                "---\ntitle: Kitchen\ncolor: green\n---\nB.\n",
                false,
            ),
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();

        let content = &home.html[home.html.find(r#"<div class="content">"#).unwrap()..];
        assert!(
            content.contains(r#"<article class="cover tone-blue">"#),
            "{content}"
        );
        assert!(
            content.contains(r#"<article class="cover tone-green">"#),
            "{content}"
        );
        assert!(
            content.contains(r#"<a href="lake.html">Lake</a>"#),
            "{content}"
        );
        assert!(
            out.body_template_errors.is_empty(),
            "{:?}",
            out.body_template_errors
        );
    }

    /// `groups` comes back in prov's order — ascending by key — however the
    /// sources happened to be handed over. In source order the same archive
    /// would read two ways depending on which document the walk reached first.
    #[test]
    fn a_templates_groups_are_ordered_by_key_not_by_arrival() {
        let index = "---\ntitle: Home\n---\n:::each{of=groups as=g}\n- :val[g.key]\n:::\n";
        let sources = vec![
            src("index.md", index, true),
            src("c.md", "---\ntitle: C\npeople: Nan\n---\nC.\n", false),
            src("a.md", "---\ntitle: A\npeople: Ada\n---\nA.\n", false),
        ];
        let opts = SiteOptions {
            arrangement: Arrangement::Grouped(Expression::parse("people").unwrap()),
            ..SiteOptions::default()
        };

        let out = render_site(&sources, &opts);
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        let ada = home.html.find("Ada").expect("an Ada group");
        let nan = home.html.find("Nan").expect("a Nan group");
        assert!(
            ada < nan,
            "ascending by key, not `Nan` first: {}",
            home.html
        );
    }

    /// One person linked under two labels is one group, named by the person's
    /// page, in a template's `groups` and in the synthesized index alike — and
    /// a link to a page this site does not carry stays text.
    #[test]
    fn a_reference_groups_by_the_page_it_names() {
        let index =
            "---\ntitle: Home\n---\n:::each{of=groups as=g}\n- :val[g.label] at :val[g.key]\n:::\n";
        let sources = vec![
            src("index.md", index, true),
            src(
                "people/ruth.md",
                "---\ntitle: Ruth Harris\nid: rth0001\n---\nRuth.\n",
                false,
            ),
            src(
                "letter.md",
                "---\ntitle: Letter\npeople: '[Ruth Harris](id:rth0001)'\n---\nL.\n",
                false,
            ),
            src(
                "recipe.md",
                "---\ntitle: Recipe\npeople:\n  - '[Grandma](id:rth0001)'\n  - '[Nan](people/ruth.md)'\n  - '[Walter](id:wlt0001)'\n---\nR.\n",
                false,
            ),
        ];
        let opts = SiteOptions {
            arrangement: Arrangement::Grouped(Expression::parse("people").unwrap()),
            ..SiteOptions::default()
        };

        let out = render_site(&sources, &opts);
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        assert_eq!(
            home.html.matches("Ruth Harris at people/ruth.md").count(),
            1,
            "three spellings, one group: {}",
            home.html
        );
        assert!(!home.html.contains("Grandma"), "{}", home.html);
        assert!(
            home.html
                .contains(r#"<li><a href="id:wlt0001">Walter</a> at "#),
            "a link to nothing here groups by its text: {}",
            home.html
        );

        let pages = build_pages(&sources, &opts);
        let recipe = pages.iter().find(|p| p.title == "Recipe").unwrap();
        assert_eq!(
            recipe.group_keys,
            vec![
                "Ruth Harris".to_string(),
                "[Walter](id:wlt0001)".to_string()
            ],
            "two links to Ruth file the recipe under her once"
        );
    }

    /// The gate property, tested as a property of the pipeline rather than of a
    /// check: `entries` is built from the sources this render was handed, and
    /// audience exclusion happens before that — so there is no path by which a
    /// withheld document reaches a template. Remove the document, and the
    /// listing simply has nothing to say about it.
    #[test]
    fn a_template_cannot_reach_a_withheld_document() {
        let index = "---\ntitle: Home\n---\n:::each{of=entries as=e}\n- :val[e.title]\n:::\n";
        let admitted = vec![
            src("index.md", index, true),
            src("public.md", "---\ntitle: Public\n---\nP.\n", false),
        ];

        let out = render_site(&admitted, &SiteOptions::default());
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();

        assert!(home.html.contains("Public"), "got {}", home.html);
        assert!(!home.html.contains("Private"), "got {}", home.html);
    }

    /// A backlink is an entry like any other, so a template addresses it with
    /// the same fields and links it with the same href.
    #[test]
    fn backlinks_are_entries_the_linked_page_can_list() {
        let body = "---\ntitle: Beta\n---\n:::each{of=backlinks as=b}\n- [:val[b.title]]({{b.href}})\n:::\n";
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nH.\n", true),
            src("a.md", "---\ntitle: Alpha\n---\nSee [Beta](b.md).\n", false),
            linked("b.md", body, &["a.md"]),
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let beta = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "b.html")
            .unwrap();

        assert!(beta.html.contains("Alpha"), "got {}", beta.html);
        assert!(beta.html.contains(r#"href="a.html""#), "got {}", beta.html);
    }

    /// One document, however many times it links here. The collector counts
    /// link *sites* — a `related:` and a sentence of prose are two — and the
    /// ordering is by path so two builds of one archive agree.
    #[test]
    fn backlinks_name_each_linking_document_once_and_in_path_order() {
        let body = "---\ntitle: Beta\n---\n:::each{of=backlinks as=b}\n:val[b.path];\n:::\n";
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nH.\n", true),
            src("z.md", "---\ntitle: Zed\n---\nZ.\n", false),
            src("a.md", "---\ntitle: Alpha\n---\nA.\n", false),
            linked("b.md", body, &["z.md", "a.md", "a.md"]),
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let beta = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "b.html")
            .unwrap();

        let listed: Vec<&str> = beta
            .html
            .split(';')
            .filter_map(|chunk| ["a.md", "z.md"].into_iter().find(|p| chunk.contains(p)))
            .collect();
        assert_eq!(listed, ["a.md", "z.md"], "got {}", beta.html);
    }

    /// The disclosure this key could have been. A page nobody in this render
    /// answers for is not named, so a caller that failed to filter its own
    /// inbound links does not publish the name of a withheld document — and a
    /// page with no backlinks at all lists nothing rather than failing.
    #[test]
    fn a_backlink_to_a_document_outside_this_render_is_not_published() {
        let body = "---\ntitle: Beta\n---\nLinked from:\n:::each{of=backlinks as=b}\n- :val[b.path]\n:::\n";
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nH.\n", true),
            linked("b.md", body, &["private.md"]),
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let beta = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "b.html")
            .unwrap();

        assert!(beta.html.contains("Linked from"), "got {}", beta.html);
        assert!(!beta.html.contains("private"), "got {}", beta.html);
        assert!(
            out.body_template_errors.is_empty(),
            "{:?}",
            out.body_template_errors
        );
    }

    /// A relation is addressed by **the name the vault gave it**. Nothing in
    /// this crate knows what a `sequel` is; it is a key because the archive
    /// declared one, and `inbound` is a mapping so the dotted path reaches it.
    #[test]
    fn an_inbound_relation_is_addressed_by_the_name_the_vault_gave_it() {
        let body = "---\ntitle: Beta\n---\n:::each{of=inbound.sequel as=s}\n- [:val[s.title]]({{s.href}})\n:::\n";
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nH.\n", true),
            src("a.md", "---\ntitle: Alpha\n---\nA.\n", false),
            SourceDoc {
                inbound: edges(&[("sequel", "a.md")]),
                ..src("b.md", body, false)
            },
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let beta = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "b.html")
            .unwrap();

        assert!(beta.html.contains("Alpha"), "got {}", beta.html);
        assert!(beta.html.contains(r#"href="a.html""#), "got {}", beta.html);
        assert!(
            out.body_template_errors.is_empty(),
            "{:?}",
            out.body_template_errors
        );
    }

    /// The other direction, and the two rules that keep the vocabulary the
    /// vault's: an edge a page *writes* is under `relations`, and a link written
    /// in prose is under neither — it has no name, and inventing one would take
    /// a name a vault may declare.
    #[test]
    fn an_outbound_relation_is_published_and_a_prose_link_is_not_named_as_one() {
        let body = "---\ntitle: Alpha\n---\nSequels:\n:::each{of=relations.sequel as=s}\n- :val[s.path]\n:::\nProse:\n:::each{of=relations.body as=s}\n- :val[s.path]\n:::\n";
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nH.\n", true),
            src("b.md", "---\ntitle: Beta\n---\nB.\n", false),
            src("c.md", "---\ntitle: Gamma\n---\nC.\n", false),
            SourceDoc {
                outbound: edges(&[("sequel", "b.md")]),
                inbound: vec![LinkEdge {
                    relation: None,
                    path: "c.md".into(),
                }],
                ..src("a.md", body, false)
            },
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let alpha = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "a.html")
            .unwrap();

        // The body, since the nav names every page's source.
        let content = &alpha.html[alpha.html.find(r#"<div class="content">"#).unwrap()..];
        assert!(content.contains("b.md"), "got {content}");
        assert!(!content.contains("c.md"), "got {content}");
        assert!(
            out.body_template_errors.is_empty(),
            "{:?}",
            out.body_template_errors
        );
    }

    /// `backlinks` is unchanged by any of it: the flat union of the typed and
    /// the prose, each document once.
    #[test]
    fn backlinks_stay_the_union_of_the_typed_and_the_untyped() {
        let body = "---\ntitle: Beta\n---\n:::each{of=backlinks as=b}\n:val[b.path];\n:::\n";
        let mut beta = src("b.md", body, false);
        beta.inbound = edges(&[("sequel", "z.md")]);
        beta.inbound.push(LinkEdge {
            relation: None,
            path: "a.md".into(),
        });
        // The same document twice, in a relation and in prose: one entry.
        beta.inbound.push(LinkEdge {
            relation: Some("sequel".into()),
            path: "a.md".into(),
        });
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nH.\n", true),
            src("z.md", "---\ntitle: Zed\n---\nZ.\n", false),
            src("a.md", "---\ntitle: Alpha\n---\nA.\n", false),
            beta,
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let beta = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "b.html")
            .unwrap();

        let listed: Vec<&str> = beta
            .html
            .split(';')
            .filter_map(|chunk| ["a.md", "z.md"].into_iter().find(|p| chunk.contains(p)))
            .collect();
        assert_eq!(listed, ["a.md", "z.md"], "got {}", beta.html);
    }

    /// A relation every one of whose targets this render cannot answer for
    /// produces no key at all. The list would render as nothing either way; the
    /// key would still be a statement that the edge exists.
    #[test]
    fn a_relation_pointing_only_outside_this_render_leaves_no_key() {
        let body = "---\ntitle: Alpha\n---\n:::if{has=relations.sequel}\nHas a sequel.\n:::\n";
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nH.\n", true),
            SourceDoc {
                outbound: edges(&[("sequel", "private.md")]),
                ..src("a.md", body, false)
            },
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let alpha = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "a.html")
            .unwrap();

        assert!(!alpha.html.contains("Has a sequel"), "got {}", alpha.html);
        assert!(!alpha.html.contains("private"), "got {}", alpha.html);
    }

    /// A manifest node's page lists the files its collected copy carries, each
    /// linked relative to the page — and leaves out a row the site does not
    /// ship.
    #[test]
    fn a_manifest_node_lists_its_files_relative_to_the_page() {
        let sources = vec![
            src(
                "index.md",
                "---\ntitle: Home\ncontents:\n  - \"[Photos](/archive/photos.yaml)\"\n---\nH.\n",
                true,
            ),
            src(
                "archive/photos.yaml",
                "---\ntitle: Photos\npart_of: \"/index.md\"\nmanifest:\n  root: /archive/photos/\n  files:\n  - path: lake.jpg\n    title: The lake\n  - path: gone.jpg\n  - path: scan.pdf\n---\n",
                false,
            ),
        ];
        let opts = SiteOptions {
            published_files: Some(
                ["archive/photos/lake.jpg", "archive/photos/scan.pdf"]
                    .map(String::from)
                    .into(),
            ),
            ..SiteOptions::default()
        };

        let out = render_site(&sources, &opts);
        let photos = &out
            .pages
            .iter()
            .find(|p| p.dest_filename == "archive/photos.html")
            .unwrap()
            .html;

        assert!(
            photos.contains(
                r#"<a href="../archive/photos/lake.jpg"><img src="../archive/photos/lake.jpg" alt="The lake" loading="lazy"></a>"#
            ),
            "got {photos}"
        );
        assert!(
            photos.contains(r#"<li><a href="../archive/photos/scan.pdf">scan.pdf</a></li>"#),
            "got {photos}"
        );
        assert!(!photos.contains("gone.jpg"), "got {photos}");
    }

    /// A held manifest node's page says who keeps its files and links its
    /// rows from where the page is, so a publisher resolves the link to the
    /// rows it ships; it lists no file.
    #[test]
    fn a_held_manifest_node_links_its_rows_relative_to_the_page() {
        let sources = vec![
            src(
                "index.md",
                "---\ntitle: Home\ncontents:\n  - \"[Photo](/archive/photo.yaml)\"\n---\nH.\n",
                true,
            ),
            src(
                "archive/photo.yaml",
                "---\ntitle: Photo\npart_of: \"/index.md\"\nmanifest:\n  root: /archive/photo/\n  held:\n    by: Harris NAS\n  count: 2\n  rows: /archive/photo.rows.json\n  sample:\n  - path: 2020/b.jpg\n    sha256: 0b\n  - path: 2020/a.jpg\n    sha256: 0a\n---\n",
                false,
            ),
        ];
        let opts = SiteOptions {
            published_files: Some(["archive/photo.rows.json"].map(String::from).into()),
            ..SiteOptions::default()
        };

        let out = render_site(&sources, &opts);
        let photo = &out
            .pages
            .iter()
            .find(|p| p.dest_filename == "archive/photo.html")
            .unwrap()
            .html;

        assert!(
            photo.contains(concat!(
                r#"<section class="held" data-held-by="Harris NAS" data-count="2">"#,
                r#"<p class="held-note">2 files, kept by Harris NAS.</p>"#,
                r#"<ul class="held-sample"><li data-sha256="0b" data-path="2020/b.jpg"></li>"#,
                r#"<li data-sha256="0a" data-path="2020/a.jpg"></li></ul>"#,
                r#"<p><a class="held-rows" href="../archive/photo.rows.json">Every file, listed</a></p>"#,
                "</section>",
            )),
            "got {photo}"
        );
        assert!(!photo.contains("manifest-gallery"), "got {photo}");
    }

    /// An album written as a page keeps its words: they come first, and the
    /// held collection of its picks after them.
    #[test]
    fn a_held_page_with_words_shows_them_before_the_collection() {
        let sources = vec![
            src(
                "index.md",
                "---\ntitle: Home\ncontents:\n  - \"[Reunion](/reunion.md)\"\n---\nH.\n",
                true,
            ),
            src(
                "reunion.md",
                "---\ntitle: Reunion\npart_of: \"/index.md\"\nmanifest:\n  root: /photo/\n  held:\n    by: Harris NAS\n  count: 1\n  rows: /reunion.rows.json\n  sample:\n  - path: 2020/b.jpg\n    sha256: 0b\n---\nThe *2019* reunion.\n",
                false,
            ),
        ];
        let opts = SiteOptions {
            published_files: Some(["reunion.rows.json"].map(String::from).into()),
            ..SiteOptions::default()
        };
        let out = render_site(&sources, &opts);
        let page = &out
            .pages
            .iter()
            .find(|p| p.dest_filename == "reunion.html")
            .unwrap()
            .html;
        let words = page.find("<em>2019</em>").expect("the words are drawn");
        let held = page
            .find(r#"<section class="held" data-held-by="Harris NAS" data-count="1">"#)
            .expect("the collection is drawn");
        assert!(words < held, "got {page}");
        assert!(page.contains(r#"href="reunion.rows.json""#), "got {page}");
    }

    /// An `::album` directive draws the album where it stands: its gallery,
    /// written from the page's own place, under its title linking to the
    /// album's page.
    #[test]
    fn an_album_directive_draws_the_album_in_the_page() {
        let sources = vec![
            src(
                "index.md",
                "---\ntitle: Home\ncontents:\n  - \"[Trip](/trip/trip.md)\"\n---\nH.\n",
                true,
            ),
            src(
                "trip/trip.md",
                "---\ntitle: Trip\npart_of: \"/index.md\"\ncontents:\n  - \"[Holiday](/trip/holiday.yaml)\"\n---\nThe beach.\n\n::album{src=\"holiday.yaml\"}\n\nAfter.\n",
                false,
            ),
            src(
                "trip/holiday.yaml",
                "---\ntitle: Holiday\npart_of: \"/trip/trip.md\"\nmanifest:\n  root: /trip/holiday/\n  files:\n  - path: a.jpg\n---\n",
                false,
            ),
        ];
        let opts = SiteOptions {
            published_files: Some(["trip/holiday/a.jpg"].map(String::from).into()),
            ..SiteOptions::default()
        };

        let out = render_site(&sources, &opts);
        let html = &out
            .pages
            .iter()
            .find(|p| p.dest_filename.starts_with("trip/") && p.html.contains("The beach."))
            .unwrap()
            .html;
        assert!(
            html.contains(r#"<figure class="embedded-album">"#),
            "got {html}"
        );
        assert!(html.contains(">Holiday</a></figcaption>"), "got {html}");
        assert!(html.contains("holiday/a.jpg"), "got {html}");
        assert!(!html.contains("data-plates-embed"), "got {html}");
        assert!(!html.contains("::album"), "got {html}");
        let beach = html.find("The beach.").unwrap();
        let album = html.find("embedded-album\"").unwrap();
        let after = html.find("After.").unwrap();
        assert!(beach < album && album < after, "in place: {html}");
    }

    /// An album the site's gate held back is not there to draw, and the
    /// directive draws nothing: no placeholder, no link, no title.
    #[test]
    fn an_album_the_site_did_not_admit_draws_nothing() {
        let sources = vec![src(
            "index.md",
            "---\ntitle: Home\n---\nThe beach.\n\n::album{src=\"holiday.yaml\"}\n\nAfter.\n",
            true,
        )];
        let out = render_site(&sources, &SiteOptions::default());
        let html = &out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap()
            .html;
        assert!(
            html.contains("The beach.") && html.contains("After."),
            "got {html}"
        );
        assert!(!html.contains("data-plates-embed"), "got {html}");
        assert!(!html.contains("holiday"), "got {html}");
    }

    /// A `::page` directive draws the page's words where it stands, its links
    /// spelled from the page drawing it; a page the site does not hold — one
    /// the gate kept from this audience — draws nothing.
    #[test]
    fn a_page_directive_draws_the_page_only_where_the_site_holds_it() {
        let parent = || {
            src(
                "day/day.md",
                "---\ntitle: Day\ncontents:\n  - \"[Note](/day/note.md)\"\n---\nMorning.\n\n::page{src=\"note.md\"}\n\nEvening.\n",
                false,
            )
        };
        let child = src(
            "day/note.md",
            "---\ntitle: Note\npart_of: \"/day/day.md\"\n---\nA *small* note, see [the day](day.md).\n",
            false,
        );
        let home = || src("index.md", "---\ntitle: Home\n---\nH.\n", true);
        let day_html = |out: &SiteRender| {
            out.pages
                .iter()
                .find(|p| p.html.contains("Morning."))
                .unwrap()
                .html
                .clone()
        };

        let both = render_site(&[home(), parent(), child], &SiteOptions::default());
        let html = day_html(&both);
        assert!(
            html.contains(r#"<section class="embedded-page">"#),
            "got {html}"
        );
        assert!(html.contains("A <em>small</em> note"), "got {html}");
        assert!(html.contains(">Note</a></header>"), "got {html}");
        assert!(!html.contains("data-plates-embed"), "got {html}");
        let (m, n, e) = (
            html.find("Morning.").unwrap(),
            html.find("small").unwrap(),
            html.find("Evening.").unwrap(),
        );
        assert!(m < n && n < e, "in place: {html}");

        let alone = render_site(&[home(), parent()], &SiteOptions::default());
        let html = day_html(&alone);
        assert!(
            html.contains("Morning.") && html.contains("Evening."),
            "got {html}"
        );
        assert!(!html.contains("small"), "got {html}");
        assert!(!html.contains("embedded-page"), "got {html}");
        assert!(!html.contains("data-plates-embed"), "got {html}");
    }

    /// Two pages that draw each other draw one level, not forever.
    #[test]
    fn pages_that_draw_each_other_draw_one_level() {
        let sources = vec![
            src(
                "index.md",
                "---\ntitle: Home\n---\nAlpha.\n\n::page{src=\"b.md\"}\n",
                true,
            ),
            src(
                "b.md",
                "---\ntitle: B\n---\nBeta.\n\n::page{src=\"index.md\"}\n",
                false,
            ),
        ];
        let out = render_site(&sources, &SiteOptions::default());
        let html = &out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap()
            .html;
        assert_eq!(html.matches("Beta.").count(), 1, "got {html}");
        assert_eq!(html.matches("Alpha.").count(), 1, "got {html}");
    }

    /// A nav link carries what a theme needs to draw its page where it is
    /// listed: the colour the page names, if any, and its source path.
    #[test]
    fn a_nav_link_says_what_colour_its_page_is_and_where_it_came_from() {
        let sources = vec![
            src(
                "index.md",
                "---\ntitle: Home\ncontents:\n  - \"[Blog](/Blog/Blog.md)\"\n---\nH.\n",
                true,
            ),
            src(
                "Blog/Blog.md",
                "---\ntitle: Blog\ncolor: green\npart_of: \"/index.md\"\ncontents:\n  - \"[Post](/Blog/post.md)\"\n---\nB.\n",
                false,
            ),
            src(
                "Blog/post.md",
                "---\ntitle: Post\npart_of: \"/Blog/Blog.md\"\n---\nP.\n",
                false,
            ),
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let home = &out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap()
            .html;

        assert!(
            home.contains(r#"<a href="Blog/index.html" data-color="green" data-source="Blog/Blog.md">Blog</a>"#),
            "got {home}"
        );
        // A page that names no colour says only where it came from.
        assert!(
            home.contains(r#"<a href="Blog/post.html" data-source="Blog/post.md">Post</a>"#),
            "got {home}"
        );
    }

    /// What a page's relations point at is in its head as well as in reach of
    /// its body: a `DC.relation` link per target, the vault's name for the
    /// relation beside it, its href relative to the page — so a reader's script
    /// can follow `transcription` without a template having printed it.
    #[test]
    fn a_relation_is_linked_from_the_head_relative_to_the_page() {
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nH.\n", true),
            src(
                "scans/notes.md",
                "---\ntitle: Notes & all\n---\nN.\n",
                false,
            ),
            SourceDoc {
                outbound: edges(&[
                    ("transcription", "scans/notes.md"),
                    ("sequel", "private.md"),
                ]),
                ..src("scans/scan.md", "---\ntitle: Scan\n---\nS.\n", false)
            },
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let page = |dest: &str| {
            &out.pages
                .iter()
                .find(|p| p.dest_filename == dest)
                .unwrap()
                .html
        };
        let scan = page("scans/scan.html");

        assert!(
            scan.contains(
                r#"<link rel="DC.relation" data-relation="transcription" href="../scans/notes.html" title="Notes &amp; all">"#
            ),
            "got {scan}"
        );
        // Declared once, whether or not an identifier declared it first.
        assert_eq!(scan.matches(r#"rel="schema.DC""#).count(), 1, "got {scan}");
        // A target this site does not publish is not named, here or anywhere.
        assert!(
            !scan.contains("sequel") && !scan.contains("private"),
            "got {scan}"
        );
        // And a page with no relations gains nothing.
        assert!(!page("scans/notes.html").contains("DC.relation"));
    }

    /// A page that has an identifier declares the schema with it, and its
    /// relations do not declare it a second time.
    #[test]
    fn relations_beside_an_identifier_share_its_schema() {
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nH.\n", true),
            src("b.md", "---\ntitle: Beta\n---\nB.\n", false),
            SourceDoc {
                outbound: edges(&[("sequel", "b.md")]),
                ..src("a.md", "---\ntitle: Alpha\nid: x8qqhzx\n---\nA.\n", false)
            },
        ];

        let out = render_site(&sources, &SiteOptions::default());
        let alpha = &out
            .pages
            .iter()
            .find(|p| p.dest_filename == "a.html")
            .unwrap()
            .html;

        assert!(
            alpha.contains(r#"<meta name="DC.identifier""#),
            "got {alpha}"
        );
        assert!(
            alpha.contains(r#"data-relation="sequel" href="b.html""#),
            "got {alpha}"
        );
        assert_eq!(
            alpha.matches(r#"rel="schema.DC""#).count(),
            1,
            "got {alpha}"
        );
    }

    /// A `{{ }}` left from an engine template: a brace outside a link
    /// destination publishes as itself and names its own page, rather than
    /// vanishing or being substituted.
    #[test]
    fn a_stray_brace_is_reported_against_the_page_that_wrote_it() {
        let index = "---\ntitle: Home\n---\nWelcome to {{ title }}.\n";
        let sources = vec![src("index.md", index, true)];

        let out = render_site(&sources, &SiteOptions::default());
        let home = &out.pages[0];

        assert!(home.html.contains("{{ title }}"), "got {}", home.html);
        assert_eq!(out.body_template_errors.len(), 1);
        assert!(
            out.body_template_errors[0].starts_with("index.md:"),
            "{:?}",
            out.body_template_errors
        );
    }

    /// A body template that will not expand publishes its own source — and says
    /// so.
    #[test]
    fn a_broken_body_template_is_reported_rather_than_swallowed() {
        let index = "---\ntitle: Home\n---\n:::if{equals=title}\nX\n:::\n";
        let sources = vec![src("index.md", index, true)];

        let out = render_site(&sources, &SiteOptions::default());

        assert_eq!(out.body_template_errors.len(), 1);
        assert!(
            out.body_template_errors[0].contains("equals"),
            "{:?}",
            out.body_template_errors
        );
    }

    #[test]
    fn a_page_can_name_its_parent_children_and_trail() {
        let index = "---\ntitle: Home\ncontents:\n  - \"[Child](/child.md)\"\n---\n:::each{of=children as=c}\n- :val[c.title]\n:::\n";
        let child = "---\ntitle: Child\npart_of: \"/index.md\"\n---\nparent: :val[parent.title]\n\n:::each{of=breadcrumbs as=b}\n- :val[b.title]\n:::\n";
        let sources = vec![src("index.md", index, true), src("child.md", child, false)];

        let out = render_site(&sources, &SiteOptions::default());
        let home = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "index.html")
            .unwrap();
        let kid = out
            .pages
            .iter()
            .find(|p| p.dest_filename == "child.html")
            .unwrap();

        assert!(home.html.contains("<li>Child</li>"), "got {}", home.html);
        assert!(kid.html.contains("parent: Home"), "got {}", kid.html);
        // Root first, this page last.
        let trail = kid
            .html
            .find("<li>Home</li>")
            .zip(kid.html.find("<li>Child</li>"));
        let (root_at, self_at) = trail.unwrap_or_else(|| panic!("got {}", kid.html));
        assert!(root_at < self_at, "got {}", kid.html);
    }

    /// The whole hand-off, end to end. These sources say nothing about what
    /// contains what — the vault spells its spine through some other relation,
    /// and `plates` walked it — so the sidebar, the breadcrumb trail and the
    /// `parent` a template names exist only because the outline was passed in.
    #[test]
    fn the_site_nests_by_the_outline_it_is_given() {
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nHi.\n", true),
            src("letters.md", "---\ntitle: Letters\n---\nBody.\n", false),
            src(
                "letters/first.md",
                "---\ntitle: The First Letter\n---\nin: :val[parent.title]\n",
                false,
            ),
        ];
        let outline = vec![OutlineNode {
            path: "index.md".into(),
            label: None,
            children: vec![OutlineNode {
                path: "letters.md".into(),
                label: None,
                children: vec![OutlineNode {
                    path: "letters/first.md".into(),
                    label: None,
                    children: Vec::new(),
                }],
            }],
        }];

        let letter = |opts: &SiteOptions| {
            render_site(&sources, opts)
                .pages
                .into_iter()
                .find(|p| p.dest_filename == "letters/first.html")
                .expect("the letter")
                .html
        };

        // The breadcrumb trail alone: the sidebar names every page either way,
        // so it is the trail that says where this one *sits*.
        let trail = |html: &str| {
            let start = html
                .find(r#"<nav class="breadcrumbs""#)
                .expect("a breadcrumb trail");
            let end = html[start..].find("</nav>").expect("a closed one") + start;
            html[start..end].to_string()
        };

        let placed = letter(&SiteOptions {
            outline,
            ..SiteOptions::default()
        });
        assert!(
            trail(&placed).contains(">Letters</a>"),
            "the trail the archive's own hierarchy gives it: {}",
            trail(&placed)
        );
        assert!(
            placed.contains("in: Letters"),
            "and the same answer where a template asks for it: {placed}"
        );

        // Without it, the same sources are three pages that know nothing about
        // each other — which is all this crate can see on its own.
        let loose = letter(&SiteOptions::default());
        assert!(
            !trail(&loose).contains(">Letters</a>"),
            "nothing here nests them: {}",
            trail(&loose)
        );
    }
    // ── The site frame: anchors, outline, pager, header and footer ──────────

    fn page_named<'a>(out: &'a SiteRender, dest: &str) -> &'a RenderedPage {
        out.pages
            .iter()
            .find(|p| p.dest_filename == dest)
            .unwrap_or_else(|| panic!("no page at {dest}"))
    }

    /// Every heading on a rendered page carries an `id` and an anchor, in
    /// each grammar, and the outline lists the `h2`–`h3` ones.
    #[test]
    fn headings_are_anchored_and_outlined() {
        let index = "---\ntitle: Home\n---\n# Home\n\n## First\n\ntext\n\n### Inner\n\n## Second\n";
        let djot = "---\ntitle: Note\n---\n## Alpha\n\n## Beta\n";
        let sources = vec![src("index.md", index, true), src("note.dj", djot, false)];
        let out = render_site(&sources, &SiteOptions::default());

        let home = &page_named(&out, "index.html").html;
        assert!(
            home.contains(r##"<h2 id="first">First <a class="heading-anchor" href="#first" aria-label="Link to this section">#</a></h2>"##),
            "got {home}"
        );
        assert!(
            home.contains(r##"<nav class="toc" aria-label="On this page"><details open><summary>On this page</summary><ul><li><a href="#first">First</a><ul><li><a href="#inner">Inner</a></li></ul></li><li><a href="#second">Second</a></li></ul></details></nav>"##),
            "got {home}"
        );

        let note = &page_named(&out, "note.html").html;
        assert!(
            note.contains(r##"<h2 id="alpha">Alpha "##),
            "djot too: {note}"
        );
        assert!(note.contains(r##"<a href="#beta">Beta</a>"##), "got {note}");
    }

    /// One heading is not an outline, and `toc: false` turns the built-in
    /// one off without taking the anchors with it.
    #[test]
    fn the_outline_is_omitted_when_short_or_refused() {
        let short = "---\ntitle: Short\n---\n## Only\n";
        let refused = "---\ntitle: Refused\ntoc: false\n---\n## One\n\n## Two\n";
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nHi.\n", true),
            src("short.md", short, false),
            src("refused.md", refused, false),
        ];
        let out = render_site(&sources, &SiteOptions::default());
        assert!(
            !page_named(&out, "short.html")
                .html
                .contains(r#"class="toc""#)
        );
        let refused = &page_named(&out, "refused.html").html;
        assert!(!refused.contains(r#"class="toc""#), "got {refused}");
        assert!(
            refused.contains(r##"<h2 id="one">"##),
            "anchors stay: {refused}"
        );
    }

    /// A page can spell its own outline: `headings` is in the body context,
    /// with the ids the anchors got — which means the body is expanded once
    /// to find them and once more with them in scope.
    #[test]
    fn a_page_can_list_its_own_headings() {
        let body = "---\ntitle: Home\n---\n:::each{of=headings as=h}\n- [:val[h.text]](#{{h.id}})\n:::\n\n## Ben & Co\n\n## Second\n";
        let out = render_site(&[src("index.md", body, true)], &SiteOptions::default());
        assert!(
            out.body_template_errors.is_empty(),
            "{:?}",
            out.body_template_errors
        );
        let home = &page_named(&out, "index.html").html;
        assert!(
            home.contains(r##"<a href="#ben-co">Ben &amp; Co</a>"##),
            "got {home}"
        );
        assert!(
            home.contains(r##"<a href="#second">Second</a>"##),
            "got {home}"
        );
    }

    /// A verbatim page is published unread, headings included: no anchors, no
    /// outline.
    #[test]
    fn a_verbatim_page_keeps_its_headings_as_written() {
        let verbatim = "---\ntitle: Landing\nlayout: verbatim\n---\n<h2>Raw</h2><h2>Rawer</h2>";
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nHi.\n", true),
            src("landing.html", verbatim, false),
        ];
        let out = render_site(&sources, &SiteOptions::default());
        assert_eq!(
            page_named(&out, "landing.html").html,
            "<h2>Raw</h2><h2>Rawer</h2>"
        );
    }

    /// The pager follows the sidebar's reading order — the front page, then
    /// its subtree depth-first — and `prev`/`next` in the body context are
    /// the same two pages.
    #[test]
    fn the_pager_and_the_context_agree_on_the_reading_order() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/a.md\"\n  - \"/b.md\"\n---\nHi.\n";
        let a = "---\ntitle: A\npart_of: \"/index.md\"\ncontents:\n  - \"/a/kid.md\"\n---\nA. Next: [:val[next.title]]({{next.href}}); prev: :val[prev.title].\n";
        let kid = "---\ntitle: Kid\npart_of: \"/a.md\"\n---\nKid.\n";
        let b = "---\ntitle: B\npart_of: \"/index.md\"\n---\nB.\n";
        let sources = vec![
            src("index.md", index, true),
            src("a.md", a, false),
            src("a/kid.md", kid, false),
            src("b.md", b, false),
        ];
        let out = render_site(&sources, &SiteOptions::default());
        assert!(
            out.body_template_errors.is_empty(),
            "{:?}",
            out.body_template_errors
        );

        let a = &page_named(&out, "a.html").html;
        assert!(
            a.contains(r#"<a class="pager-prev" rel="prev" href="index.html"><span>Previous</span> Home</a>"#),
            "got {a}"
        );
        assert!(
            a.contains(
                r#"<a class="pager-next" rel="next" href="a/kid.html"><span>Next</span> Kid</a>"#
            ),
            "got {a}"
        );
        assert!(
            a.contains(r#"Next: <a href="a/kid.html">Kid</a>; prev: Home."#),
            "the context names the same neighbours: {a}"
        );

        let kid = &page_named(&out, "a/kid.html").html;
        assert!(
            kid.contains(r#"rel="next" href="../b.html""#),
            "depth-first, rebased: {kid}"
        );
        let b = &page_named(&out, "b.html").html;
        assert!(!b.contains("pager-next"), "the last page has no next: {b}");
    }

    /// A `hide_from_nav` page is in no sequence: no pager, and nothing points
    /// at it.
    #[test]
    fn a_hidden_page_is_in_no_sequence() {
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\nHi.\n", true),
            src("a.md", "---\ntitle: A\n---\nA.\n", false),
            src(
                "h.md",
                "---\ntitle: H\nhide_from_nav: true\n---\nH.\n",
                false,
            ),
        ];
        let out = render_site(&sources, &SiteOptions::default());
        assert!(!page_named(&out, "h.html").html.contains(r#"class="pager""#));
        assert!(!page_named(&out, "a.html").html.contains("h.html"));
    }

    /// A rootless site's synthesized front page heads the order, so the first
    /// entry's "previous" is the front page.
    #[test]
    fn a_synthesized_front_page_heads_the_reading_order() {
        let sources = vec![
            src("a.md", "---\ntitle: A\n---\nA.\n", false),
            src("b.md", "---\ntitle: B\n---\nB.\n", false),
        ];
        let out = render_site(&sources, &SiteOptions::default());
        let a = &page_named(&out, "a.html").html;
        assert!(a.contains(r#"rel="prev" href="index.html""#), "got {a}");
        let home = &page_named(&out, "index.html").html;
        assert!(home.contains(r#"rel="next" href="a.html""#), "got {home}");
    }

    fn frame(path: &str, source: &str) -> Option<FrameDoc> {
        Some(FrameDoc {
            path: path.to_string(),
            source: source.to_string(),
        })
    }

    /// The header and footer are documents rendered for every page: templated
    /// against that page's context, with links rewritten to its depth.
    #[test]
    fn the_header_and_footer_are_rendered_per_page() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/notes/entry.md\"\n---\nHi.\n";
        let entry = "---\ntitle: Entry\npart_of: \"/index.md\"\n---\nE.\n";
        let opts = SiteOptions {
            site_title: Some("My Site".into()),
            header: frame(
                ".config/sites/docs/header.md",
                "---\ntitle: never published\n---\n- [Home](/index.md)\n- [About](/about.md)\n",
            ),
            footer: frame(
                ".config/sites/docs/footer.md",
                "© :val[site.title] · you are reading :val[page.title]\n",
            ),
            ..SiteOptions::default()
        };
        let out = render_site(
            &[
                src("index.md", index, true),
                src("notes/entry.md", entry, false),
            ],
            &opts,
        );
        assert!(
            out.body_template_errors.is_empty(),
            "{:?}",
            out.body_template_errors
        );

        let home = &page_named(&out, "index.html").html;
        assert!(
            home.contains(r#"<header class="site-header"><ul>"#),
            "the header is a rendered document: {home}"
        );
        assert!(
            home.contains(r#"<a href="index.html">Home</a>"#),
            "got {home}"
        );
        assert!(
            home.contains(
                r#"<span class="unpublished-link" title="This page isn’t published">About</span>"#
            ),
            "a link to a page the site does not publish goes inert: {home}"
        );
        assert!(
            home.contains("© My Site · you are reading Home"),
            "the footer names the page: {home}"
        );
        assert!(
            !home.contains("never published"),
            "the frame's own metadata is unread"
        );

        let entry = &page_named(&out, "notes/entry.html").html;
        assert!(
            entry.contains(r#"<a href="../index.html">Home</a>"#),
            "rebased: {entry}"
        );
        assert!(entry.contains("you are reading Entry"), "got {entry}");
        assert!(
            entry.contains(r#"</footer>"#)
                && entry.contains(r#"<footer class="site-footer"><p>© "#),
            "the footer is inside the shell's footer: {entry}"
        );
    }

    /// A `:vis` region in a frame is filtered for the site's audience, so one
    /// footer can carry a line only one audience sees.
    #[test]
    fn a_frame_is_filtered_for_the_audience() {
        let footer = ":::vis{.family}\nfor family\n:::\n\n:::vis{.public}\nfor everyone\n:::\n";
        let sources = vec![src("index.md", "---\ntitle: Home\n---\nHi.\n", true)];
        let out = render_site(
            &sources,
            &SiteOptions {
                audience: Some("public".into()),
                footer: frame("footer.md", footer),
                ..SiteOptions::default()
            },
        );
        let home = &page_named(&out, "index.html").html;
        assert!(home.contains("for everyone"), "got {home}");
        assert!(!home.contains("for family"), "got {home}");
    }

    /// A frame whose template will not expand publishes its source and says
    /// so, named as the site's header or footer rather than as a page.
    #[test]
    fn a_broken_frame_is_reported_against_the_frame() {
        let sources = vec![src("index.md", "---\ntitle: Home\n---\nHi.\n", true)];
        let out = render_site(
            &sources,
            &SiteOptions {
                header: frame(
                    ".config/sites/docs/header.md",
                    ":::if{equals=title}\nX\n:::\n",
                ),
                ..SiteOptions::default()
            },
        );
        assert_eq!(
            out.body_template_errors.len(),
            1,
            "{:?}",
            out.body_template_errors
        );
        assert!(
            out.body_template_errors[0].starts_with("site header .config/sites/docs/header.md:"),
            "{:?}",
            out.body_template_errors
        );
    }

    /// A site that declares no frame publishes empty frame elements — the
    /// stylesheet collapses them — and the attribution line still lands.
    #[test]
    fn an_undeclared_frame_is_an_empty_slot() {
        let sources = vec![src("index.md", "---\ntitle: Home\n---\nHi.\n", true)];
        let out = render_site(&sources, &SiteOptions::default());
        let home = &page_named(&out, "index.html").html;
        assert!(
            home.contains(r#"<header class="site-header"></header>"#),
            "got {home}"
        );
        assert!(
            home.contains(r#"<footer class="site-footer"></footer>"#),
            "got {home}"
        );
    }

    /// A template names the new slots like any other.
    #[test]
    fn a_template_may_place_the_frame_the_outline_and_the_pager() {
        let index = "---\ntitle: Home\ncontents:\n  - \"/a.md\"\n---\n## One\n\n## Two\n";
        let sources = vec![
            src("index.md", index, true),
            src(
                "a.md",
                "---\ntitle: A\npart_of: \"/index.md\"\n---\nA.\n",
                false,
            ),
        ];
        let out = render_site(
            &sources,
            &SiteOptions {
                template: Some(
                    "<a href=\"{{root_prefix}}index.html\">home</a>[{{{site_header}}}][{{{toc}}}][{{{content}}}][{{{pager}}}][{{{site_footer}}}]"
                        .to_string(),
                ),
                header: frame("h.md", "H\n"),
                footer: frame("f.md", "F\n"),
                ..SiteOptions::default()
            },
        );
        assert!(out.template_error.is_none(), "{:?}", out.template_error);
        let home = &page_named(&out, "index.html").html;
        assert!(
            home.starts_with(r#"<a href="index.html">home</a>[<p>H</p>"#),
            "got {home}"
        );
        assert!(home.contains(r#"[<nav class="toc""#), "got {home}");
        assert!(home.contains(r#"[<nav class="pager""#), "got {home}");
        assert!(home.ends_with("[<p>F</p>\n]"), "got {home}");
    }

    /// An HTML page that is a whole document publishes as itself; a fragment
    /// sits in the site's frame like any body.
    #[test]
    fn an_html_page_that_is_a_whole_document_is_itself_and_a_fragment_is_framed() {
        let sources = vec![
            src(
                "index.md",
                "---
title: Home
---
Hi.
",
                true,
            ),
            src(
                "poster.html",
                "---
title: Poster
---
<!DOCTYPE html>
<html><body><p>mine</p></body></html>
",
                false,
            ),
            src(
                "note.html",
                "---
title: Note
---
<p>a fragment</p>
",
                false,
            ),
        ];
        let render = render_site(&sources, &SiteOptions::default());
        let html = |dest: &str| {
            &render
                .pages
                .iter()
                .find(|p| p.dest_filename == dest)
                .unwrap()
                .html
        };
        assert_eq!(
            html("poster.html"),
            "<!DOCTYPE html>
<html><body><p>mine</p></body></html>
"
        );
        let note = html("note.html");
        assert!(note.starts_with("<!DOCTYPE html>"), "{note}");
        assert!(note.contains("<p>a fragment</p>"));
    }

    /// `layout: site` puts a whole HTML document back in the frame, because an
    /// explicit layout always wins over the default.
    #[test]
    fn an_explicit_layout_wins_over_the_whole_document_default() {
        let layout = |value: Option<&str>, body: &str| {
            PageLayout::for_document(value, ContentFormat::Html, body)
        };
        assert_eq!(layout(None, "<!doctype html><p>x"), PageLayout::Verbatim);
        assert_eq!(
            layout(None, "  <!-- note -->\n<HTML lang=en>"),
            PageLayout::Verbatim
        );
        assert_eq!(layout(None, "<htmlish>"), PageLayout::Site);
        assert_eq!(layout(None, "<p>x</p>"), PageLayout::Site);
        assert_eq!(layout(Some("site"), "<!doctype html>"), PageLayout::Site);
        assert_eq!(layout(Some("bare"), "<!doctype html>"), PageLayout::Bare);
        assert_eq!(
            PageLayout::for_document(None, ContentFormat::Markdown, "<!doctype html>"),
            PageLayout::Site,
            "only an HTML body is sniffed"
        );
    }

    /// A colour is a name or nothing: a hex or anything a class list cannot
    /// hold is dropped rather than written into one.
    #[test]
    fn a_color_that_is_not_a_name_is_dropped() {
        assert_eq!(color_name("green"), Some("green".to_string()));
        assert_eq!(color_name(" slate-2 "), Some("slate-2".to_string()));
        assert_eq!(color_name("#ff0000"), None);
        assert_eq!(color_name("Green"), None);
        assert_eq!(color_name("a\" onmouseover=\"x"), None);
    }

    /// A caller's extension: its slots compile in the site's template, fill
    /// per page from the page, its nav and every other page, and see the facts
    /// a theme draws from — here, which listed pages are pictures. An image
    /// attachment's `picture` is its payload from the root; a HEIC, a page of
    /// prose that embeds a photograph, and a payload the site does not ship
    /// have none.
    #[test]
    fn an_extension_fills_its_slots_from_the_pages_a_page_lists() {
        use crate::shell::{ExtensionContext, SlotKind};

        struct Cards;
        impl ShellExtension for Cards {
            fn slots(&self) -> &[(&'static str, SlotKind)] {
                &[("cards", SlotKind::Raw), ("front", SlotKind::Text)]
            }
            fn fill(
                &self,
                page: &PublishedPage,
                cx: &ExtensionContext<'_>,
            ) -> HashMap<String, String> {
                fn current(nodes: &[SiteNavNode]) -> Option<&SiteNavNode> {
                    nodes.iter().find_map(|n| {
                        if n.is_current {
                            Some(n)
                        } else {
                            current(&n.children)
                        }
                    })
                }
                let current = current(&cx.nav.tree);
                let cards = current
                    .map(|node| {
                        node.children
                            .iter()
                            .map(|child| {
                                let picture = cx
                                    .pages
                                    .get(&child.href)
                                    .and_then(|p| p.picture.as_deref())
                                    .unwrap_or("-");
                                format!("[{}|{}{picture}]", child.title, cx.root_prefix)
                            })
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                HashMap::from([
                    ("cards".to_string(), cards),
                    (
                        "front".to_string(),
                        format!("{} <{}>", cx.front_title, page.title),
                    ),
                ])
            }
        }

        let sources = vec![
            src(
                "index.md",
                "---\ntitle: Family\ncontents:\n  - '[Album](album/album.md)'\n---\nHello.\n",
                true,
            ),
            src(
                "album/album.md",
                "---\ntitle: Album\npart_of: /index.md\ncontents:\n  - attachments/beach.jpg.yaml\n  - attachments/phone.heic.yaml\n  - attachments/secret.png.yaml\n  - trip.md\n---\nPictures.\n",
                false,
            ),
            src(
                "album/attachments/beach.jpg.md",
                "---\ntitle: The Beach\ncontent: beach.jpg\nattachment: true\npart_of: /album/album.md\n---\n",
                false,
            ),
            src(
                "album/attachments/phone.heic.md",
                "---\ntitle: From the Phone\ncontent: phone.heic\nattachment: true\npart_of: /album/album.md\n---\n",
                false,
            ),
            src(
                "album/attachments/secret.png.md",
                "---\ntitle: Kept Back\ncontent: secret.png\nattachment: true\npart_of: /album/album.md\n---\n",
                false,
            ),
            src(
                "album/trip.md",
                "---\ntitle: The Trip\npart_of: /album/album.md\n---\n![](attachments/beach.jpg)\n",
                false,
            ),
        ];
        let render = render_site(
            &sources,
            &SiteOptions {
                template: Some("{{front}}|{{{cards}}}|{{{content}}}".to_string()),
                shell_extension: Some(Arc::new(Cards)),
                published_files: Some(
                    [
                        "album/attachments/beach.jpg",
                        "album/attachments/phone.heic",
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                ),
                generate_seo: false,
                generate_feeds: false,
                ..SiteOptions::default()
            },
        );
        assert!(
            render.template_error.is_none(),
            "{:?}",
            render.template_error
        );
        let album = &render
            .pages
            .iter()
            .find(|p| p.dest_filename == "album/index.html")
            .unwrap()
            .html;
        assert!(
            album.starts_with(
                "Family &lt;Album&gt;|[The Beach|../album/attachments/beach.jpg]\
                 [From the Phone|../-][Kept Back|../-][The Trip|../-]|"
            ),
            "{album}"
        );
    }

    /// A page's `cover:` is the picture it names, from the root, in either
    /// spelling a link field takes — and none where it names a file a browser
    /// cannot draw, one the site does not ship, or nothing at all. Never the
    /// page's first image: the cover is chosen, not found.
    #[test]
    fn a_cover_is_the_picture_a_page_names_and_the_site_ships() {
        use crate::shell::{ExtensionContext, SlotKind};

        struct Covers;
        impl ShellExtension for Covers {
            fn slots(&self) -> &[(&'static str, SlotKind)] {
                &[("cover", SlotKind::Text)]
            }
            fn fill(
                &self,
                page: &PublishedPage,
                _cx: &ExtensionContext<'_>,
            ) -> HashMap<String, String> {
                let cover = page.cover.clone().unwrap_or_else(|| "-".to_string());
                HashMap::from([("cover".to_string(), cover)])
            }
        }

        let book = |name: &str, cover: &str| {
            src(
                &format!("{name}/{name}.md"),
                &format!(
                    "---\ntitle: {name}\npart_of: /index.md\ncover: {cover}\n---\n![](first.jpg)\n"
                ),
                false,
            )
        };
        let sources = vec![
            src("index.md", "---\ntitle: Home\n---\n![](home.jpg)\n", true),
            book("bare", "portrait.jpg"),
            book("linked", "\"[Cover](<my cover.svg>)\""),
            book("heic", "phone.heic"),
            book("withheld", "secret.jpg"),
            book("outside", "https://example.com/x.jpg"),
        ];
        let render = render_site(
            &sources,
            &SiteOptions {
                template: Some("{{cover}}".to_string()),
                shell_extension: Some(Arc::new(Covers)),
                published_files: Some(
                    [
                        "home.jpg",
                        "bare/portrait.jpg",
                        "linked/my cover.svg",
                        "heic/phone.heic",
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                ),
                generate_seo: false,
                generate_feeds: false,
                ..SiteOptions::default()
            },
        );
        assert!(
            render.template_error.is_none(),
            "{:?}",
            render.template_error
        );
        let cover_of = |dest: &str| {
            render
                .pages
                .iter()
                .find(|p| p.dest_filename == dest)
                .unwrap_or_else(|| panic!("no {dest}"))
                .html
                .clone()
        };
        assert_eq!(cover_of("index.html"), "-");
        assert_eq!(cover_of("bare/index.html"), "bare/portrait.jpg");
        assert_eq!(cover_of("linked/index.html"), "linked/my cover.svg");
        assert_eq!(cover_of("heic/index.html"), "-");
        assert_eq!(cover_of("withheld/index.html"), "-");
        assert_eq!(cover_of("outside/index.html"), "-");
    }

    /// A slot no extension declares is a template error, and the site falls
    /// back to the built-in shell rather than losing its pages.
    #[test]
    fn a_slot_nobody_declared_is_a_template_error() {
        let sources = vec![src("index.md", "---\ntitle: Home\n---\nHi.\n", true)];
        let render = render_site(
            &sources,
            &SiteOptions {
                template: Some("{{{shelf}}}".to_string()),
                ..SiteOptions::default()
            },
        );
        let err = render.template_error.expect("an unknown slot");
        assert!(err.contains("unknown shell slot `shelf`"), "{err}");
        assert!(render.pages[0].html.starts_with("<!DOCTYPE html>"));
    }

    /// The built-in shell draws no colour and keeps the title heading: a
    /// page's `color:` is a fact for a caller's theme, not a style of this one.
    #[test]
    fn the_built_in_shell_writes_no_colour() {
        let sources = vec![src(
            "index.md",
            "---\ntitle: Home\ncolor: green\n---\n# Home\n\nHi.\n",
            true,
        )];
        let render = render_site(&sources, &SiteOptions::default());
        let html = &render.pages[0].html;
        assert!(!html.contains("page-head"), "{html}");
        assert!(!html.contains("tone-green"));
        assert!(html.contains("<h1"), "the title heading stays in the body");
    }
}
