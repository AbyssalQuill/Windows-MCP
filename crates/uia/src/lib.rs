//! UI Automation. CONTRACT FILE: keep the public signatures.
//!
//! Spec: docs/spec-tools.md §2–§3 (what goes into the tree, classification,
//! output format) with the fixes in DESIGN.md §2. Speed: one subtree
//! CacheRequest (FindAllBuildCache / BuildUpdatedCache TreeScope_Subtree) per
//! window, windows processed in parallel on MTA threads, connection/transaction
//! timeouts so a hung app cannot stall the snapshot, English control-type names
//! from ControlType ids.

mod com;
mod extract;
pub mod model;
mod ops;
pub mod targets;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use windows::Win32::UI::Accessibility::*;
use wm_core::{Point, Rect};

use com::{Mta, client, pool};
use model::{Ctx, Kind, Out};

#[derive(Clone, Debug, Default)]
pub struct SnapshotOpts {
    /// Explicit target windows (HWNDs). Empty = default set: the foreground app
    /// window plus visible non-app top-level windows (taskbar, popups, menus,
    /// tray flyouts) like the Python server; the desktop (Progman) only when
    /// nothing else is focused.
    pub windows: Vec<isize>,
    /// Browser windows: return page DOM elements + page text nodes instead of
    /// browser chrome.
    pub dom: bool,
    /// Keep only elements intersecting this rect (and add app windows that
    /// intersect it to the target set).
    pub region: Option<Rect>,
    /// Element budget (default 500 via env WINMCP_MAX_ELEMENTS).
    pub max_elements: usize,
    /// Include word-level boxes for text controls (slow; default false).
    pub words: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Element {
    /// 1-based id shown as [#id] in the tree; stable until the next Snapshot.
    pub id: u32,
    pub name: String,
    /// English lower-case type: "button", "edit", "list item", "menu item", "hyperlink", ...
    pub control_type: String,
    /// Suggested action: click | fill | toggle | select | slide | scroll
    pub action: String,
    pub rect: Rect,
    pub center: Point,
    pub window: isize,
    pub window_name: String,
    pub focused: bool,
    pub scrollable: bool,
    pub value: Option<String>,
    pub automation_id: String,
}

pub struct TreeSnapshot {
    /// Rendered tree text (see spec-tools §3.7, plus "[#id] " before each element):
    /// desktop
    ///     ├── window "Untitled - Notepad"
    ///     │   ├── menu bar "Application"
    ///     │   │   └── [#1] (35,60) menu item "File"  [action: click]
    pub text: String,
    pub elements: Vec<Element>,
    pub truncated: bool,
    /// Windows whose provider timed out / failed (skipped).
    pub failed_windows: Vec<String>,
    pub elapsed_ms: f64,
}

/// Pattern actions for `Element`.
#[derive(Clone, Debug)]
pub enum ElementAction {
    /// Return details: name, type, value, states, patterns supported, rect, text (TextPattern/Value, <= 4000 chars).
    Get,
    Invoke,
    Toggle,
    Expand,
    Collapse,
    /// SelectionItem.Select (or AddToSelection when `add`).
    Select { add: bool },
    SetValue(String),
    Focus,
    ScrollIntoView,
    /// RangeValue.SetValue
    SetRange(f64),
}

#[derive(Clone, Debug, Serialize)]
pub struct BrowserTab {
    pub index: usize,
    pub title: String,
    pub selected: bool,
    pub rect: Rect,
}

/// Per-window timing of the latest snapshot (for benchmarks / profiling).
#[derive(Clone, Debug, Serialize)]
pub struct WindowTiming {
    pub hwnd: isize,
    pub name: String,
    pub process: String,
    /// Cross-process cache build + local walk.
    pub ms: f64,
    /// Of which the single cross-process cache build.
    pub cache_ms: f64,
    pub nodes: usize,
    pub elements: usize,
    pub error: Option<String>,
}

pub(crate) struct Entry {
    pub el: Element,
    pub handle: Option<Mta<IUIAutomationElement>>,
    pub rid: Vec<i32>,
}

#[derive(Default)]
pub(crate) struct State {
    pub entries: Vec<Entry>,
    pub timings: Vec<WindowTiming>,
}

impl State {
    pub fn id_for_rid(&self, rid: &[i32]) -> Option<u32> {
        if rid.is_empty() {
            return None;
        }
        self.entries.iter().find(|e| e.rid == rid).map(|e| e.el.id)
    }
}

pub(crate) struct Inner {
    pub state: Mutex<State>,
    /// Serialises snapshot/act/find so the element map is consistent.
    pub op: Mutex<()>,
}

/// Handle to the UIA worker. Cheap to clone; all calls are synchronous and
/// internally run on MTA threads that own the IUIAutomation client(s).
#[derive(Clone)]
pub struct Uia {
    inner: Arc<Inner>,
}

const WINDOW_DEADLINE: Duration = Duration::from_millis(com::TIMEOUT_MS as u64 + 700);
const CALL_TIMEOUT: Duration = Duration::from_millis(com::TIMEOUT_MS as u64 * 3);

struct WinRes {
    out: Out,
    handles: HashMap<usize, (Mta<IUIAutomationElement>, Vec<i32>)>,
    ms: f64,
    cache_ms: f64,
    nodes: usize,
}

fn default_budget() -> usize {
    let v = wm_core::util::env_u64("WINMCP_MAX_ELEMENTS", 0);
    let v = if v == 0 { wm_core::util::env_u64("WINDOWS_MCP_MAX_TREE_ELEMENTS", 500) } else { v };
    if v == 0 { 500 } else { v as usize }
}

impl Uia {
    /// Create the client lazily on first use (CoCreateInstance CUIAutomation8
    /// on an MTA thread). Never blocks > 100 ms.
    pub fn new() -> anyhow::Result<Self> {
        wm_core::win::init_process();
        // Warm the pool and the client in the background.
        pool().spawn(|| {
            let _ = client();
        });
        Ok(Uia { inner: Arc::new(Inner { state: Mutex::new(State::default()), op: Mutex::new(()) }) })
    }

    /// Build a snapshot and store its element map (replacing the previous one).
    pub fn snapshot(&self, opts: SnapshotOpts) -> anyhow::Result<TreeSnapshot> {
        let t0 = Instant::now();
        let _g = self.inner.op.lock();
        let targets = if opts.windows.is_empty() {
            targets::default_targets(opts.region, opts.dom)
        } else {
            targets::explicit_targets(&opts.windows)
        };
        let budget = if opts.max_elements == 0 { default_budget() } else { opts.max_elements };
        let inner = self.inner.clone();
        let region = opts.region;
        let dom = opts.dom;
        let filter = extract::Filter::from_env();
        pool().run(CALL_TIMEOUT + Duration::from_secs(1), move || -> anyhow::Result<TreeSnapshot> {
            let cl = client()?;
            let vs = wm_core::win::virtual_screen();
            // Fan out: one job per window.
            let (tx, rx) = crossbeam_channel::unbounded();
            for (i, t) in targets.iter().enumerate() {
                let tx = tx.clone();
                let t = t.clone();
                pool().spawn(move || {
                    let r = snapshot_window(&cl.0, &t, filter, dom, region, vs);
                    let _ = tx.send((i, r));
                });
            }
            drop(tx);
            let mut res: Vec<Option<anyhow::Result<WinRes>>> = (0..targets.len()).map(|_| None).collect();
            let deadline = Instant::now() + WINDOW_DEADLINE;
            let mut got = 0;
            while got < targets.len() {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left) {
                    Ok((i, r)) => {
                        res[i] = Some(r);
                        got += 1;
                    }
                    Err(_) => break,
                }
            }
            let mut failed = Vec::new();
            let mut timings = Vec::new();
            let mut outs: Vec<(usize, WinRes)> = Vec::new();
            for (i, r) in res.into_iter().enumerate() {
                let t = &targets[i];
                match r {
                    Some(Ok(w)) => {
                        timings.push(WindowTiming {
                            hwnd: t.hwnd,
                            name: t.name.clone(),
                            process: t.process.clone(),
                            ms: w.ms,
                            cache_ms: w.cache_ms,
                            nodes: w.nodes,
                            elements: w.out.count(),
                            error: None,
                        });
                        if t.primary || !w.out.children.is_empty() {
                            outs.push((i, w));
                        }
                    }
                    other => {
                        let err = match other {
                            Some(Err(e)) => e.to_string(),
                            _ => "timed out".into(),
                        };
                        if t.primary {
                            failed.push(format!("{} ({})", t.name, err));
                        }
                        timings.push(WindowTiming {
                            hwnd: t.hwnd,
                            name: t.name.clone(),
                            process: t.process.clone(),
                            ms: f64::NAN,
                            cache_ms: f64::NAN,
                            nodes: 0,
                            elements: 0,
                            error: Some(err),
                        });
                    }
                }
            }
            // Budget in render order.
            let mut left = budget;
            let mut truncated = false;
            for (_, w) in outs.iter_mut() {
                if left == 0 {
                    truncated |= !w.out.children.is_empty();
                    w.out.children.clear();
                    continue;
                }
                truncated |= model::apply_budget(&mut w.out, &mut left);
            }
            let wins: Vec<Out> = outs.iter().map(|(_, w)| w.out.clone()).collect();
            let mut entries: Vec<Entry> = Vec::new();
            let mut text = model::render(&wins, |wi, o| {
                let (ti, w) = &mut outs[wi];
                let t = &targets[*ti];
                let e = o.el.as_ref().unwrap();
                let id = entries.len() as u32 + 1;
                let (handle, rid) = match w.handles.remove(&e.node) {
                    Some((h, r)) => (Some(h), r),
                    None => (None, Vec::new()),
                };
                entries.push(Entry {
                    el: Element {
                        id,
                        name: o.name.clone(),
                        control_type: o.ctype.to_string(),
                        action: e.action.to_string(),
                        rect: e.rect,
                        center: e.center,
                        window: t.hwnd,
                        window_name: t.name.clone(),
                        focused: e.focused,
                        scrollable: e.scrollable,
                        value: e.value.clone(),
                        automation_id: e.aid.clone(),
                    },
                    handle,
                    rid,
                });
                id
            });
            if wins.is_empty() {
                text = "No elements".into();
            }
            if truncated {
                text.push_str(&format!(
                    "\n\n... [truncated: reached the {budget}-element capture limit — some elements were not visited. Narrow the view (filter by window, scroll to the area of interest, use_dom=True for a browser page) or raise WINMCP_MAX_ELEMENTS for a complete tree.]"
                ));
            }
            let elements: Vec<Element> = entries.iter().map(|e| e.el.clone()).collect();
            let old = std::mem::replace(&mut *inner.state.lock(), State { entries, timings });
            drop(old); // released on this MTA thread
            drop(outs);
            Ok(TreeSnapshot { text, elements, truncated, failed_windows: failed, elapsed_ms: t0.elapsed().as_secs_f64() * 1e3 })
        })?
    }

    /// Per-window timings of the latest snapshot.
    pub fn last_timings(&self) -> Vec<WindowTiming> {
        self.inner.state.lock().timings.clone()
    }

    /// Element from the latest snapshot by id.
    pub fn element(&self, id: u32) -> anyhow::Result<Element> {
        let st = self.inner.state.lock();
        if st.entries.is_empty() {
            anyhow::bail!("Desktop state is empty. Please call Snapshot first.");
        }
        st.entries
            .get((id as usize).wrapping_sub(1))
            .map(|e| e.el.clone())
            .ok_or_else(|| anyhow::anyhow!("Element id {id} out of range (1..={})", st.entries.len()))
    }

    /// Run a pattern action on an element of the latest snapshot. Returns a
    /// one-line result ("Invoked button \"Save\".") or details for Get.
    pub fn act(&self, id: u32, action: ElementAction) -> anyhow::Result<String> {
        let _g = self.inner.op.lock();
        let inner = self.inner.clone();
        pool().run(CALL_TIMEOUT, move || ops::act(&inner, id, action))?
    }

    /// Focused element description: (name, english type, rect, window hwnd).
    pub fn focused(&self) -> anyhow::Result<Option<Element>> {
        let inner = self.inner.clone();
        pool().run(CALL_TIMEOUT, move || ops::focused(&inner))?
    }

    /// Find elements in a window (or the foreground window when None) whose
    /// name/automation id/value contains `text` (case-insensitive). Cheap:
    /// one FindAll with a property condition when possible. Used by WaitFor.
    pub fn find(&self, window: Option<isize>, text: &str, limit: usize) -> anyhow::Result<Vec<Element>> {
        let _g = self.inner.op.lock();
        let inner = self.inner.clone();
        let text = text.to_string();
        pool().run(CALL_TIMEOUT, move || ops::find(&inner, window, &text, limit))?
    }

    /// Visible text of a window (TextPattern DocumentRange / visible ranges, or
    /// concatenated Text/Edit/Document names+values). For terminals and pages.
    /// Returns at most `max_chars` (tail if `tail`).
    pub fn window_text(&self, hwnd: isize, max_chars: usize, tail: bool) -> anyhow::Result<String> {
        pool().run(CALL_TIMEOUT, move || ops::window_text(hwnd, max_chars, tail))?
    }

    /// Browser tabs of a Chromium/Firefox window (TabItem controls in the tab strip).
    pub fn browser_tabs(&self, hwnd: isize) -> anyhow::Result<Vec<BrowserTab>> {
        pool().run(CALL_TIMEOUT, move || ops::browser_tabs(hwnd).map(|v| v.into_iter().map(|t| t.tab).collect()))?
    }

    /// Select a browser tab by index (SelectionItem.Select / Invoke / click fallback returns its center).
    pub fn select_tab(&self, hwnd: isize, index: usize) -> anyhow::Result<String> {
        pool().run(CALL_TIMEOUT, move || ops::select_tab(hwnd, index))?
    }

    /// Current URL from the address bar edit (Value pattern), if found.
    pub fn browser_url(&self, hwnd: isize) -> anyhow::Result<Option<String>> {
        pool().run(CALL_TIMEOUT, move || ops::browser_url(hwnd))?
    }

    /// Page text of a browser window (RootWebArea / document subtree text
    /// nodes), with scroll position hints "Reached top"/"Scroll down to see more".
    pub fn page_text(&self, hwnd: isize, max_chars: usize) -> anyhow::Result<String> {
        pool().run(CALL_TIMEOUT, move || ops::page_text(hwnd, max_chars))?
    }
}

fn snapshot_window(
    cl: &com::Client,
    t: &targets::Target,
    filter: extract::Filter,
    dom: bool,
    region: Option<Rect>,
    vs: Rect,
) -> anyhow::Result<WinRes> {
    let t0 = Instant::now();
    if !com::responsive(t.hwnd, com::PROBE_MS) {
        anyhow::bail!("not responding");
    }
    // Full mode keeps live element references for act() (~5-10% slower than None).
    let req = extract::cache_request(cl, TreeScope_Subtree, filter, true, extract::PROPS)?;
    let (mut a, cache_ms) = extract::window_arena(cl, t.uia_hwnd, &req)?;
    let mut clip = a.nodes[0].rect.intersect(&vs);
    if clip.is_empty() {
        clip = wm_core::win::window_rect(t.hwnd).intersect(&vs);
    }
    if let Some(r) = region {
        clip = clip.intersect(&r);
    }
    let ctx = Ctx { browser: t.is_browser, dom, clip };
    let out = model::build_window(&a.nodes, ctx, t.name.clone());
    let mut handles = HashMap::new();
    collect(&out, &mut |node| {
        if let Some(h) = a.elems.get_mut(node).and_then(Option::take) {
            handles.insert(node, (Mta(h), std::mem::take(&mut a.nodes[node].rid)));
        }
    });
    let nodes = a.nodes.len();
    drop(a);
    Ok(WinRes { out, handles, ms: t0.elapsed().as_secs_f64() * 1e3, cache_ms, nodes })
}

/// Benchmark hook: time one subtree cache build of `hwnd` with the first
/// `nprops` snapshot properties. Returns (ms, nodes).
#[doc(hidden)]
pub fn bench_cache(hwnd: isize, nprops: usize, onscreen: bool, full: bool, scope: i32) -> anyhow::Result<(f64, usize)> {
    pool().run(CALL_TIMEOUT, move || -> anyhow::Result<(f64, usize)> {
        let cl = &client()?.0;
        let f = if onscreen { extract::Filter::Onscreen } else { extract::Filter::Control };
        let req = extract::cache_request(cl, TreeScope(scope), f, full, &extract::PROPS[..nprops.min(extract::PROPS.len())])?;
        let t = Instant::now();
        let root = unsafe { cl.uia.ElementFromHandleBuildCache(wm_core::win::hwnd(hwnd), &req)? };
        let ms = t.elapsed().as_secs_f64() * 1e3;
        let mut n = 0usize;
        let mut st = vec![root];
        while let Some(e) = st.pop() {
            n += 1;
            if let Ok(k) = unsafe { e.GetCachedChildren() } {
                let len = unsafe { k.Length() }.unwrap_or(0);
                for i in 0..len {
                    if let Ok(c) = unsafe { k.GetElement(i) } {
                        st.push(c);
                    }
                }
            }
        }
        Ok((ms, n))
    })?
}

fn collect(o: &Out, f: &mut impl FnMut(usize)) {
    if o.kind == Kind::Elem
        && let Some(e) = &o.el
    {
        f(e.node);
    }
    for c in &o.children {
        collect(c, f);
    }
}
