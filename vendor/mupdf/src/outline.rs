use crate::link::LinkDestination;

/// a tree of the outline of a document (also known as table of contents).
#[derive(Debug)]
pub struct Outline {
    pub title: String,
    pub uri: Option<String>,
    pub dest: Option<LinkDestination>,
    pub down: Vec<Outline>,
}

/// One entry visited by [`Document::walk_outline`](crate::Document::walk_outline).
#[derive(Debug, Clone)]
pub struct OutlineItem {
    /// The title, bounded by the walk (empty when the entry has none).
    pub title: String,
    /// Nesting level; 0 is the top level.
    pub depth: u32,
    /// The in-document destination; `None` for external links, missing or unresolvable targets.
    pub dest: Option<LinkDestination>,
}
