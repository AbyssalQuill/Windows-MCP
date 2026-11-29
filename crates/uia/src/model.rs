//! Pure (COM-free) part of the snapshot: cached-node model, classification
//! (spec-tools §3.4), budget, tree rendering (§3.7 + explicit ids).

use wm_core::text::{one_line, quote};
use wm_core::{Point, Rect};

// UIA control type ids (UIA_*ControlTypeId).
pub mod ct {
    pub const BUTTON: i32 = 50000;
    pub const CHECK_BOX: i32 = 50002;
    pub const COMBO_BOX: i32 = 50003;
    pub const EDIT: i32 = 50004;
    pub const HYPERLINK: i32 = 50005;
    pub const IMAGE: i32 = 50006;
    pub const LIST_ITEM: i32 = 50007;
    pub const LIST: i32 = 50008;
    pub const MENU: i32 = 50009;
    pub const MENU_BAR: i32 = 50010;
    pub const MENU_ITEM: i32 = 50011;
    pub const PROGRESS_BAR: i32 = 50012;
    pub const RADIO_BUTTON: i32 = 50013;
    pub const SCROLL_BAR: i32 = 50014;
    pub const SLIDER: i32 = 50015;
    pub const SPINNER: i32 = 50016;
    pub const STATUS_BAR: i32 = 50017;
    pub const TAB: i32 = 50018;
    pub const TAB_ITEM: i32 = 50019;
    pub const TEXT: i32 = 50020;
    pub const TOOL_BAR: i32 = 50021;
    pub const TREE: i32 = 50023;
    pub const TREE_ITEM: i32 = 50024;
    pub const CUSTOM: i32 = 50025;
    pub const GROUP: i32 = 50026;
    pub const DATA_GRID: i32 = 50028;
    pub const DATA_ITEM: i32 = 50029;
    pub const DOCUMENT: i32 = 50030;
    pub const SPLIT_BUTTON: i32 = 50031;
    pub const WINDOW: i32 = 50032;
    pub const PANE: i32 = 50033;
    pub const HEADER_ITEM: i32 = 50035;
    pub const TABLE: i32 = 50036;
    pub const APP_BAR: i32 = 50040;
}

const NAMES: [&str; 41] = [
    "button", "calendar", "check box", "combo box", "edit", "hyperlink", "image", "list item", "list", "menu",
    "menu bar", "menu item", "progress bar", "radio button", "scroll bar", "slider", "spinner", "status bar", "tab",
    "tab item", "text", "tool bar", "tool tip", "tree", "tree item", "custom", "group", "thumb", "data grid",
    "data item", "document", "split button", "window", "pane", "header", "header item", "table", "title bar",
    "separator", "semantic zoom", "app bar",
];

/// English lower-case control type name from a UIA ControlType id.
pub fn type_name(id: i32) -> &'static str {
    NAMES.get((id - 50000) as usize).copied().unwrap_or("element")
}

pub fn is_interactive_type(t: i32) -> bool {
    use ct::*;
    matches!(
        t,
        BUTTON | LIST_ITEM | MENU_ITEM | EDIT | CHECK_BOX | RADIO_BUTTON | COMBO_BOX | HYPERLINK | SPLIT_BUTTON
            | TAB_ITEM | TREE_ITEM | DATA_ITEM | HEADER_ITEM | SPINNER | SLIDER | SCROLL_BAR
    )
}
fn is_informative(t: i32) -> bool {
    matches!(t, ct::TEXT | ct::IMAGE | ct::STATUS_BAR)
}
fn is_structural(t: i32) -> bool {
    use ct::*;
    matches!(t, PANE | GROUP | CUSTOM | TOOL_BAR | TAB | MENU_BAR | MENU | LIST | TREE | DATA_GRID | TABLE | APP_BAR | WINDOW)
}

/// Suggested action for an English type name (spec §3.7 `_action_for`).
pub fn action_for(t: i32) -> &'static str {
    match t {
        ct::EDIT => "fill",
        ct::CHECK_BOX => "toggle",
        ct::COMBO_BOX | ct::RADIO_BUTTON => "select",
        ct::SLIDER => "slide",
        ct::DOCUMENT => "scroll",
        _ => "click",
    }
}

/// One cached UIA element, already read out of COM.
#[derive(Clone, Debug, Default)]
pub struct RawNode {
    pub ct: i32,
    pub name: String,
    pub aid: String,
    pub rect: Rect,
    pub offscreen: bool,
    pub enabled: bool,
    pub focused: bool,
    pub focusable: bool,
    pub password: bool,
    pub accel: String,
    pub value: Option<String>,
    pub vscroll: bool,
    pub hscroll: bool,
    pub vpct: f64,
    pub hpct: f64,
    pub expand: Option<i32>,
    pub toggle: Option<i32>,
    pub range: Option<(f64, f64, f64)>,
    pub modal: bool,
    pub selected: Option<bool>,
    pub rid: Vec<i32>,
    pub children: Vec<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Window,
    Group,
    Elem,
    Text,
}

#[derive(Clone, Debug)]
pub struct ElData {
    /// Index of the raw node in the window arena.
    pub node: usize,
    pub rect: Rect,
    pub center: Point,
    pub action: &'static str,
    pub focused: bool,
    pub scrollable: bool,
    pub value: Option<String>,
    pub aid: String,
    /// Pre-rendered meta suffix (after the action).
    pub meta: String,
}

#[derive(Clone, Debug)]
pub struct Out {
    pub kind: Kind,
    pub ctype: &'static str,
    pub name: String,
    pub el: Option<ElData>,
    pub children: Vec<Out>,
}

impl Out {
    pub fn group(ctype: &'static str, name: String) -> Out {
        Out { kind: Kind::Group, ctype, name, el: None, children: Vec::new() }
    }
    pub fn window(name: String) -> Out {
        Out { kind: Kind::Window, ctype: "window", name, el: None, children: Vec::new() }
    }
    /// Count of element + text lines in this subtree.
    pub fn count(&self) -> usize {
        let me = matches!(self.kind, Kind::Elem | Kind::Text) as usize;
        me + self.children.iter().map(Out::count).sum::<usize>()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Ctx {
    pub browser: bool,
    /// DOM mode: render only the page (interactive + informative text).
    pub dom: bool,
    /// Window rect ∩ virtual screen (∩ region): element boxes are clipped to it.
    pub clip: Rect,
}

pub fn fmt_num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

const NAME_MAX: usize = 120;
const VALUE_MAX: usize = 100;
const TEXT_MAX: usize = 300;

struct Walker<'a> {
    a: &'a [RawNode],
    c: Ctx,
}

impl<'a> Walker<'a> {
    fn visible_box(&self, n: &RawNode) -> Option<Rect> {
        let r = n.rect.intersect(&self.c.clip);
        (!r.is_empty()).then_some(r)
    }

    fn elem(&self, i: usize, n: &RawNode, name: String, rect: Rect, scrollable: bool, interactive: bool) -> Out {
        let action = if interactive { action_for(n.ct) } else { "scroll" };
        let mut m = String::new();
        if n.focused {
            m.push_str("  [focused]");
        }
        if n.password {
            m.push_str("  [password]");
        }
        let mut value = None;
        if !n.password && interactive {
            let v = match n.ct {
                ct::SLIDER | ct::SPINNER | ct::SCROLL_BAR | ct::PROGRESS_BAR => {
                    n.range.map(|r| fmt_num(r.0)).or_else(|| n.value.clone())
                }
                ct::EDIT | ct::COMBO_BOX | ct::DOCUMENT | ct::IMAGE | ct::LIST_ITEM | ct::DATA_ITEM | ct::BUTTON
                | ct::SPLIT_BUTTON | ct::TREE_ITEM => n.value.clone(),
                ct::HYPERLINK => None,
                _ => n.value.clone(),
            };
            if let Some(v) = v {
                let v1 = one_line(&v, VALUE_MAX);
                // Don't repeat the name as value (common for list items / buttons).
                if !v1.is_empty() && v1 != name {
                    m.push_str(&format!("  [value:{}]", quote(&v1)));
                }
                value = Some(v);
            }
        }
        if let Some((_, lo, hi)) = n.range.filter(|_| interactive) {
            m.push_str(&format!("  [range:{}-{}]", fmt_num(lo), fmt_num(hi)));
        }
        if let Some(t) = n.toggle.filter(|_| interactive) {
            match t {
                0 => m.push_str("  [toggle:off]"),
                1 => m.push_str("  [toggle:on]"),
                _ => {}
            }
        }
        if let Some(e) = n.expand.filter(|_| interactive) {
            match e {
                0 => m.push_str("  [state:collapsed]"),
                1 => m.push_str("  [state:expanded]"),
                2 => m.push_str("  [state:partially expanded]"),
                _ => {}
            }
        }
        if n.selected == Some(true) && interactive {
            m.push_str("  [selected]");
        }
        if !n.accel.is_empty() {
            m.push_str(&format!("  [shortcut:{}]", one_line(&n.accel, 30)));
        }
        if scrollable {
            if n.vscroll {
                m.push_str(&format!("  [v:{}%]", fmt_num(n.vpct.max(0.0))));
            }
            if n.hscroll {
                m.push_str(&format!("  [h:{}%]", fmt_num(n.hpct.max(0.0))));
            }
        }
        Out {
            kind: Kind::Elem,
            ctype: type_name(n.ct),
            name,
            el: Some(ElData {
                node: i,
                rect,
                center: rect.center(),
                action,
                focused: n.focused,
                scrollable,
                value,
                aid: n.aid.clone(),
                meta: m,
            }),
            children: Vec::new(),
        }
    }

    /// Name of the first text-ish descendant (for unnamed links / groups).
    fn descendant_text(&self, i: usize, depth: usize) -> Option<String> {
        if depth > 6 {
            return None;
        }
        for &c in &self.a[i].children {
            let n = &self.a[c];
            if !n.name.trim().is_empty() && matches!(n.ct, ct::TEXT | ct::HYPERLINK | ct::IMAGE) {
                return Some(n.name.clone());
            }
            if let Some(t) = self.descendant_text(c, depth + 1) {
                return Some(t);
            }
        }
        None
    }

    fn first_child_type(&self, i: usize) -> Option<i32> {
        self.a[i].children.first().map(|&c| self.a[c].ct)
    }

    /// Classify node `i` and append its output (or its children's, when the
    /// node itself is transparent) to `out`.
    fn walk(&self, i: usize, in_dom: bool, under_el: bool, out: &mut Vec<Out>, depth: usize) {
        if depth > 400 {
            return;
        }
        let n = &self.a[i];
        let b = self.c.browser;
        // Scroll bars (and their line/page buttons) are noise: the scrollable
        // container already reports [v:%] and Scroll does the job.
        if n.ct == ct::SCROLL_BAR {
            return;
        }
        // Page root inside a browser window.
        if b && !in_dom && n.ct == ct::DOCUMENT {
            let mut doc = match self.visible_box(n) {
                Some(r) if !n.offscreen => {
                    let name = one_line(&n.name, NAME_MAX);
                    self.elem(i, n, name, r, n.vscroll || n.hscroll, true)
                }
                _ => Out::group("document", one_line(&n.name, NAME_MAX)),
            };
            for &c in &n.children {
                self.walk(c, true, false, &mut doc.children, depth + 1);
            }
            out.push(doc);
            return;
        }
        let vis_box = self.visible_box(n);
        let shown = vis_box.is_some()
            && (!n.offscreen || n.ct == ct::EDIT || (n.ct == ct::LIST_ITEM && b))
            && n.enabled;
        let focusable = n.focusable
            || matches!(n.ct, ct::EDIT | ct::BUTTON | ct::CHECK_BOX | ct::RADIO_BUTTON | ct::TAB_ITEM | ct::LIST_ITEM);
        let name = one_line(&n.name, NAME_MAX);
        let scrollable = !n.offscreen && n.vscroll && vis_box.is_some();

        let mut interactive = false;
        if shown {
            interactive = if b && n.ct == ct::DATA_ITEM && !focusable {
                false
            } else if (!b && n.ct == ct::IMAGE && focusable) || is_interactive_type(n.ct) || n.ct == ct::DOCUMENT {
                true
            } else if n.ct == ct::GROUP && b {
                n.expand.is_some_and(|e| e != 3) || (in_dom && n.focusable)
            } else {
                false
            };
        }

        let mut me: Option<Out> = None;
        if interactive {
            let mut nm = name.clone();
            let mut keep = true;
            if in_dom {
                // _dom_correction
                match n.ct {
                    ct::LIST_ITEM | ct::DATA_ITEM if self.first_child_type(i) == Some(ct::HYPERLINK) => keep = false,
                    ct::GROUP => {
                        keep = false;
                        if n.focusable && let Some(t) = self.descendant_text(i, 0) {
                            nm = one_line(&t, NAME_MAX);
                            keep = true;
                        }
                    }
                    ct::HYPERLINK if nm.is_empty() => {
                        if let Some(t) = self.descendant_text(i, 0) {
                            nm = one_line(&t, NAME_MAX);
                        }
                    }
                    _ => {}
                }
                if nm.is_empty() && !matches!(n.ct, ct::EDIT | ct::COMBO_BOX) {
                    keep = false;
                }
            } else if nm.is_empty() && !matches!(n.ct, ct::EDIT | ct::COMBO_BOX | ct::DOCUMENT | ct::SLIDER) {
                keep = false;
            }
            if keep {
                me = Some(self.elem(i, n, nm, vis_box.unwrap(), scrollable, true));
            }
        } else if scrollable && !is_interactive_type(n.ct) && !is_informative(n.ct) {
            let nm = if !name.is_empty() {
                name.clone()
            } else if !n.aid.is_empty() {
                one_line(&n.aid, NAME_MAX)
            } else {
                String::new()
            };
            me = Some(self.elem(i, n, nm, vis_box.unwrap(), true, false));
        } else if in_dom && self.c.dom && !under_el && is_informative(n.ct) && n.ct != ct::IMAGE && shown {
            let t = one_line(&n.name, TEXT_MAX);
            if !t.is_empty() {
                out.push(Out { kind: Kind::Text, ctype: "text", name: t, el: None, children: Vec::new() });
            }
            return;
        } else if !in_dom && !n.offscreen && is_structural(n.ct) && !name.is_empty() {
            me = Some(Out::group(type_name(n.ct), name.clone()));
        }

        let under = under_el || me.as_ref().is_some_and(|o| o.kind == Kind::Elem && !o.name.is_empty());
        match me {
            Some(mut o) => {
                for &c in &n.children {
                    self.walk(c, in_dom, under, &mut o.children, depth + 1);
                }
                if matches!(n.ct, ct::LIST_ITEM | ct::DATA_ITEM | ct::TREE_ITEM) && o.kind == Kind::Elem {
                    fold_cells(&mut o);
                }
                if o.kind == Kind::Group && o.children.is_empty() {
                    return;
                }
                out.push(o);
            }
            None => {
                for &c in &n.children {
                    self.walk(c, in_dom, under, out, depth + 1);
                }
            }
        }
    }
}

/// Fold leaf edit cells of a list/data item (Explorer details view, grids)
/// into one `[cells: a | b]` meta on the item instead of one line per cell.
fn fold_cells(o: &mut Out) {
    let name = o.name.clone();
    let mut cells: Vec<String> = Vec::new();
    o.children.retain(|c| {
        let leaf_cell = c.kind == Kind::Elem && c.ctype == "edit" && c.children.is_empty();
        if leaf_cell {
            let v = c.el.as_ref().and_then(|e| e.value.clone()).map(|v| one_line(&v, 60)).unwrap_or_default();
            if !v.is_empty() && v != name {
                cells.push(v);
            }
        }
        !leaf_cell
    });
    if !cells.is_empty()
        && let Some(e) = o.el.as_mut()
    {
        e.meta.push_str(&format!("  [cells: {}]", cells.join(" | ")));
    }
}

/// Find the first visible modal child window (BFS).
fn find_modal(a: &[RawNode]) -> Option<usize> {
    let mut q: std::collections::VecDeque<usize> = a.first().map(|r| r.children.clone()).unwrap_or_default().into();
    while let Some(i) = q.pop_front() {
        let n = &a[i];
        if n.ct == ct::WINDOW && n.modal && !n.offscreen && !n.rect.is_empty() {
            return Some(i);
        }
        q.extend(n.children.iter().copied());
    }
    None
}

/// First browser page root (Document) in BFS order.
pub fn find_document(a: &[RawNode]) -> Option<usize> {
    let mut q: std::collections::VecDeque<usize> = std::iter::once(0).collect();
    while let Some(i) = q.pop_front() {
        let n = a.get(i)?;
        if n.ct == ct::DOCUMENT {
            return Some(i);
        }
        q.extend(n.children.iter().copied());
    }
    None
}

/// Build the output tree for one window. `a[0]` is the window element.
pub fn build_window(a: &[RawNode], c: Ctx, title: String) -> Out {
    let mut w = Out::window(title);
    if a.is_empty() {
        return w;
    }
    let wk = Walker { a, c };
    if c.dom {
        if let Some(d) = find_document(a) {
            wk.walk(d, false, false, &mut w.children, 0);
        }
        return w;
    }
    if let Some(m) = find_modal(a) {
        let n = &a[m];
        let mut dlg = Out::group("window", format!("{} (modal)", one_line(&n.name, NAME_MAX)));
        for &c in &n.children {
            wk.walk(c, false, false, &mut dlg.children, 1);
        }
        w.children.push(dlg);
        return w;
    }
    for &ch in &a[0].children {
        wk.walk(ch, false, false, &mut w.children, 1);
    }
    w
}

/// Keep only the first `left` element/text lines (preorder); prune groups
/// left empty. Returns true if something was cut.
pub fn apply_budget(o: &mut Out, left: &mut usize) -> bool {
    let mut cut = false;
    let mut keep = 0usize;
    for ch in o.children.iter_mut() {
        if *left == 0 {
            cut = true;
            break;
        }
        if matches!(ch.kind, Kind::Elem | Kind::Text) {
            *left -= 1;
        }
        cut |= apply_budget(ch, left);
        keep += 1;
    }
    if keep < o.children.len() {
        o.children.truncate(keep);
        cut = true;
    }
    o.children.retain(|c| !(c.kind == Kind::Group && c.children.is_empty()));
    cut
}

/// Render windows under a `desktop` root. `on_elem(win_index, &ElData) -> id`
/// assigns the id of each element line (in render order).
pub fn render(windows: &[Out], mut on_elem: impl FnMut(usize, &Out) -> u32) -> String {
    let mut s = String::with_capacity(4096);
    s.push_str("desktop\n");
    for (wi, w) in windows.iter().enumerate() {
        let last = wi + 1 == windows.len();
        line(&mut s, "    ", last, w, wi, &mut on_elem);
    }
    if s.ends_with('\n') {
        s.pop();
    }
    s
}

fn line(s: &mut String, prefix: &str, last: bool, o: &Out, wi: usize, f: &mut impl FnMut(usize, &Out) -> u32) {
    s.push_str(prefix);
    s.push_str(if last { "└── " } else { "├── " });
    match o.kind {
        Kind::Window | Kind::Group => {
            s.push_str(o.ctype);
            s.push(' ');
            s.push_str(&quote(&o.name));
        }
        Kind::Text => {
            s.push_str("text ");
            s.push_str(&quote(&o.name));
        }
        Kind::Elem => {
            let e = o.el.as_ref().unwrap();
            let id = f(wi, o);
            s.push_str(&format!(
                "[#{id}] ({},{}) {} {}  [action: {}]{}",
                e.center.x,
                e.center.y,
                o.ctype,
                quote(&o.name),
                e.action,
                e.meta
            ));
        }
    }
    s.push('\n');
    let p = format!("{prefix}{}", if last { "    " } else { "│   " });
    for (i, c) in o.children.iter().enumerate() {
        line(s, &p, i + 1 == o.children.len(), c, wi, f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(ct: i32, name: &str, r: Rect, ch: Vec<usize>) -> RawNode {
        RawNode { ct, name: name.into(), rect: r, enabled: true, children: ch, ..Default::default() }
    }

    fn sample() -> Vec<RawNode> {
        let w = Rect::new(0, 0, 800, 600);
        vec![
            n(ct::WINDOW, "Untitled - Notepad", w, vec![1, 4, 5]),
            n(ct::MENU_BAR, "Application", Rect::new(0, 30, 800, 50), vec![2, 3]),
            n(ct::MENU_ITEM, "File", Rect::new(10, 30, 50, 50), vec![]),
            n(ct::MENU_ITEM, "Edit", Rect::new(50, 30, 90, 50), vec![]),
            RawNode { value: Some("hello".into()), focused: true, vscroll: true, ..n(ct::DOCUMENT, "Text editor", Rect::new(0, 50, 800, 580), vec![]) },
            n(ct::BUTTON, "Zero", Rect::new(5, 5, 5, 5), vec![]),
        ]
    }

    #[test]
    fn names_and_actions() {
        assert_eq!(type_name(ct::LIST_ITEM), "list item");
        assert_eq!(type_name(ct::MENU_ITEM), "menu item");
        assert_eq!(type_name(ct::HYPERLINK), "hyperlink");
        assert_eq!(type_name(ct::APP_BAR), "app bar");
        assert_eq!(action_for(ct::EDIT), "fill");
        assert_eq!(fmt_num(12.0), "12");
        assert_eq!(fmt_num(0.5), "0.5");
    }

    #[test]
    fn renders_tree_with_ids() {
        let a = sample();
        let c = Ctx { browser: false, dom: false, clip: Rect::new(0, 0, 1920, 1080) };
        let w = build_window(&a, c, "Untitled - Notepad".into());
        let mut next = 0;
        let t = render(&[w], |_, _| {
            next += 1;
            next
        });
        let want = "desktop\n    └── window \"Untitled - Notepad\"\n        ├── menu bar \"Application\"\n        │   ├── [#1] (30,40) menu item \"File\"  [action: click]\n        │   └── [#2] (70,40) menu item \"Edit\"  [action: click]\n        └── [#3] (400,315) document \"Text editor\"  [action: scroll]  [focused]  [value:\"hello\"]  [v:0%]";
        assert_eq!(t, want);
    }

    #[test]
    fn budget_cuts_and_prunes() {
        let a = sample();
        let c = Ctx { browser: false, dom: false, clip: Rect::new(0, 0, 1920, 1080) };
        let mut w = build_window(&a, c, "N".into());
        assert_eq!(w.count(), 3);
        let mut left = 1;
        assert!(apply_budget(&mut w, &mut left));
        assert_eq!(w.count(), 1);
    }

    #[test]
    fn modal_hides_rest() {
        let mut a = sample();
        a[0].children.push(6);
        a.push(RawNode { modal: true, ..n(ct::WINDOW, "Save As", Rect::new(100, 100, 500, 400), vec![7]) });
        a.push(n(ct::BUTTON, "Save", Rect::new(400, 350, 480, 380), vec![]));
        let c = Ctx { browser: false, dom: false, clip: Rect::new(0, 0, 1920, 1080) };
        let w = build_window(&a, c, "N".into());
        assert_eq!(w.count(), 1);
        assert_eq!(w.children[0].name, "Save As (modal)");
    }

    #[test]
    fn dom_mode_text_and_links() {
        let w = Rect::new(0, 0, 1000, 800);
        let a = vec![
            n(ct::WINDOW, "Example - Edge", w, vec![1, 2]),
            n(ct::TAB_ITEM, "Example", Rect::new(0, 0, 200, 30), vec![]),
            RawNode { vscroll: true, ..n(ct::DOCUMENT, "Example Domain", Rect::new(0, 80, 1000, 800), vec![3, 4, 5]) },
            n(ct::TEXT, "Example Domain", Rect::new(10, 100, 300, 130), vec![]),
            n(ct::HYPERLINK, "", Rect::new(10, 200, 100, 220), vec![6]),
            n(ct::LIST_ITEM, "", Rect::new(10, 300, 100, 320), vec![7]),
            n(ct::TEXT, "More information...", Rect::new(10, 200, 100, 220), vec![]),
            n(ct::HYPERLINK, "Docs", Rect::new(10, 300, 100, 320), vec![]),
        ];
        let c = Ctx { browser: true, dom: true, clip: w };
        let o = build_window(&a, c, "Example - Edge".into());
        let t = render(&[o], |_, _| 1);
        assert!(t.contains("text \"Example Domain\""), "{t}");
        assert!(t.contains("hyperlink \"More information...\""), "{t}");
        assert!(!t.contains("text \"More information...\""), "{t}");
        assert!(!t.contains("tab item"), "{t}");
        assert!(!t.contains("list item"), "{t}");
        // Non-DOM mode keeps browser chrome too.
        let o = build_window(&a, Ctx { dom: false, ..c }, "E".into());
        let t = render(&[o], |_, _| 1);
        assert!(t.contains("tab item \"Example\"") && t.contains("hyperlink \"Docs\""), "{t}");
    }
}
