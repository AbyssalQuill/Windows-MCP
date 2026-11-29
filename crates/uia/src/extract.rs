//! One subtree CacheRequest per window, then an in-process walk of the
//! cached tree into a COM-free arena (`RawNode`) plus element handles.

use anyhow::{Result, anyhow};
use windows::Win32::UI::Accessibility::*;
use wm_core::Rect;

use crate::com::{Client, Var, cached};
use crate::model::{RawNode, ct};

pub const PROPS: &[UIA_PROPERTY_ID] = &[
    UIA_NamePropertyId,
    UIA_AutomationIdPropertyId,
    UIA_ControlTypePropertyId,
    UIA_BoundingRectanglePropertyId,
    UIA_IsOffscreenPropertyId,
    UIA_IsEnabledPropertyId,
    UIA_HasKeyboardFocusPropertyId,
    UIA_IsKeyboardFocusablePropertyId,
    UIA_IsPasswordPropertyId,
    UIA_AcceleratorKeyPropertyId,
    UIA_RuntimeIdPropertyId,
    UIA_ValueValuePropertyId,
    UIA_ScrollVerticallyScrollablePropertyId,
    UIA_ScrollHorizontallyScrollablePropertyId,
    UIA_ScrollVerticalScrollPercentPropertyId,
    UIA_ScrollHorizontalScrollPercentPropertyId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_RangeValueValuePropertyId,
    UIA_RangeValueMinimumPropertyId,
    UIA_RangeValueMaximumPropertyId,
    UIA_WindowIsModalPropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
];

/// Tree filter for snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    /// UIA ControlView.
    Control,
    /// ControlView minus offscreen elements (except edits and list items,
    /// which the classifier may still keep).
    Onscreen,
}

impl Filter {
    pub fn from_env() -> Filter {
        match wm_core::util::env_str("WINMCP_UIA_FILTER").as_deref() {
            Some("control") => Filter::Control,
            _ => Filter::Onscreen,
        }
    }
}

pub fn cache_request(c: &Client, scope: TreeScope, filter: Filter, full: bool, props: &[UIA_PROPERTY_ID]) -> Result<IUIAutomationCacheRequest> {
    unsafe {
        let r = c.uia.CreateCacheRequest()?;
        for &p in props {
            r.AddProperty(p)?;
        }
        r.SetTreeScope(scope)?;
        r.SetAutomationElementMode(if full { AutomationElementMode_Full } else { AutomationElementMode_None })?;
        let cond = match filter {
            Filter::Control => c.control_view.clone(),
            Filter::Onscreen => {
                let on = c.uia.CreatePropertyCondition(UIA_IsOffscreenPropertyId, &Var::from_bool(false).0)?;
                let edit = c.uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &Var::from_i32(ct::EDIT).0)?;
                let li = c.uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &Var::from_i32(ct::LIST_ITEM).0)?;
                let any = c.uia.CreateOrConditionFromNativeArray(&[Some(on), Some(edit), Some(li)])?;
                c.uia.CreateAndCondition(&c.control_view, &any)?
            }
        };
        r.SetTreeFilter(&cond)?;
        Ok(r)
    }
}

fn b(v: windows::core::Result<windows::core::BOOL>) -> bool {
    v.map(|x| x.as_bool()).unwrap_or(false)
}
fn s(v: windows::core::Result<windows::core::BSTR>) -> String {
    v.map(|x| clean_text(&x.to_string())).unwrap_or_default()
}

/// Normalise CR / CRLF (RichEdit, consoles) to LF, then wm_core::text::clean
/// (which would otherwise drop lone CRs and glue lines together).
/// Also strips bidi marks (U+200E/F, U+202A–E, U+2066–9) that Explorer puts
/// around dates.
pub fn clean_text(s: &str) -> String {
    let bidi = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    if s.contains('\r') || s.contains(bidi) {
        let t: String = s.replace("\r\n", "\n").chars().filter(|&c| !bidi(c)).map(|c| if c == '\r' { '\n' } else { c }).collect();
        wm_core::text::clean(&t)
    } else {
        wm_core::text::clean(s)
    }
}

/// Read one cached element into a RawNode (all in-process).
pub fn read_node(e: &IUIAutomationElement) -> RawNode {
    unsafe {
        let ctype = e.CachedControlType().map(|c| c.0).unwrap_or(0);
        let r = e.CachedBoundingRectangle().unwrap_or_default();
        let mut n = RawNode {
            ct: ctype,
            name: s(e.CachedName()),
            aid: s(e.CachedAutomationId()),
            rect: Rect::new(r.left, r.top, r.right, r.bottom),
            offscreen: b(e.CachedIsOffscreen()),
            enabled: b(e.CachedIsEnabled()),
            focused: b(e.CachedHasKeyboardFocus()),
            focusable: b(e.CachedIsKeyboardFocusable()),
            ..Default::default()
        };
        n.rid = cached(e, UIA_RuntimeIdPropertyId).map(|v| v.i32s()).unwrap_or_default();
        let interactive = crate::model::is_interactive_type(ctype);
        if interactive || ctype == ct::DOCUMENT {
            n.accel = s(e.CachedAcceleratorKey());
        }
        if matches!(ctype, ct::EDIT | ct::DOCUMENT) {
            n.password = b(e.CachedIsPassword());
        }
        if matches!(ctype, ct::EDIT | ct::COMBO_BOX | ct::DOCUMENT | ct::SPINNER | ct::DATA_ITEM | ct::TREE_ITEM | ct::LIST_ITEM)
        {
            n.value = cached(e, UIA_ValueValuePropertyId).and_then(|v| v.string()).map(|v| clean_text(&v));
            if n.value.as_deref() == Some("") {
                n.value = None;
            }
        }
        n.vscroll = cached(e, UIA_ScrollVerticallyScrollablePropertyId).and_then(|v| v.bool()).unwrap_or(false);
        n.hscroll = cached(e, UIA_ScrollHorizontallyScrollablePropertyId).and_then(|v| v.bool()).unwrap_or(false);
        if n.vscroll {
            n.vpct = cached(e, UIA_ScrollVerticalScrollPercentPropertyId).and_then(|v| v.f64()).unwrap_or(0.0);
        }
        if n.hscroll {
            n.hpct = cached(e, UIA_ScrollHorizontalScrollPercentPropertyId).and_then(|v| v.f64()).unwrap_or(0.0);
        }
        if interactive || ctype == ct::GROUP {
            n.expand = cached(e, UIA_ExpandCollapseExpandCollapseStatePropertyId).and_then(|v| v.i32());
        }
        if matches!(
            ctype,
            ct::BUTTON | ct::CHECK_BOX | ct::MENU_ITEM | ct::SPLIT_BUTTON | ct::TREE_ITEM | ct::LIST_ITEM | ct::DATA_ITEM
        ) {
            n.toggle = cached(e, UIA_ToggleToggleStatePropertyId).and_then(|v| v.i32());
        }
        if matches!(ctype, ct::SLIDER | ct::SPINNER | ct::PROGRESS_BAR | ct::SCROLL_BAR) {
            let g = |p| cached(e, p).and_then(|v: Var| v.f64());
            if let (Some(v), Some(lo), Some(hi)) =
                (g(UIA_RangeValueValuePropertyId), g(UIA_RangeValueMinimumPropertyId), g(UIA_RangeValueMaximumPropertyId))
            {
                n.range = Some((v, lo, hi));
            }
        }
        if ctype == ct::WINDOW {
            n.modal = cached(e, UIA_WindowIsModalPropertyId).and_then(|v| v.bool()).unwrap_or(false);
        }
        if matches!(ctype, ct::TAB_ITEM | ct::LIST_ITEM | ct::RADIO_BUTTON | ct::TREE_ITEM | ct::DATA_ITEM) {
            n.selected = cached(e, UIA_SelectionItemIsSelectedPropertyId).and_then(|v| v.bool());
        }
        n
    }
}

pub struct Arena {
    pub nodes: Vec<RawNode>,
    pub elems: Vec<Option<IUIAutomationElement>>,
    /// Branches cut because a RuntimeId repeated an ancestor's.
    pub cycles: usize,
}

pub const MAX_NODES: usize = 30_000;
const MAX_DEPTH: usize = 400;

/// Walk a cached subtree rooted at `root` (already built with TreeScope_Subtree).
pub fn arena(root: IUIAutomationElement) -> Arena {
    let mut a = Arena { nodes: Vec::with_capacity(512), elems: Vec::with_capacity(512), cycles: 0 };
    let mut parent: Vec<usize> = Vec::with_capacity(512);
    a.nodes.push(read_node(&root));
    a.elems.push(Some(root));
    parent.push(usize::MAX);
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    while let Some((i, depth)) = stack.pop() {
        if depth >= MAX_DEPTH || a.nodes.len() >= MAX_NODES {
            continue;
        }
        let Some(e) = a.elems[i].clone() else { continue };
        let Ok(kids) = (unsafe { e.GetCachedChildren() }) else { continue };
        let len = unsafe { kids.Length() }.unwrap_or(0);
        let mut ch = Vec::with_capacity(len.max(0) as usize);
        for k in 0..len {
            let Ok(ce) = (unsafe { kids.GetElement(k) }) else { continue };
            let node = read_node(&ce);
            // Cycle guard: RuntimeId equal to an ancestor's.
            if !node.rid.is_empty() {
                let mut p = i;
                let mut cyc = false;
                while p != usize::MAX {
                    if a.nodes[p].rid == node.rid {
                        cyc = true;
                        break;
                    }
                    p = parent[p];
                }
                if cyc {
                    a.cycles += 1;
                    continue;
                }
            }
            let j = a.nodes.len();
            a.nodes.push(node);
            a.elems.push(Some(ce));
            parent.push(i);
            ch.push(j);
            if a.nodes.len() >= MAX_NODES {
                break;
            }
        }
        for &j in ch.iter().rev() {
            stack.push((j, depth + 1));
        }
        a.nodes[i].children = ch;
    }
    a
}

/// Snapshot one window: one cross-process call, then local walk.
pub fn window_arena(c: &Client, hwnd: isize, req: &IUIAutomationCacheRequest) -> Result<(Arena, f64)> {
    let t = std::time::Instant::now();
    let root = unsafe { c.uia.ElementFromHandleBuildCache(wm_core::win::hwnd(hwnd), req) }
        .map_err(|e| anyhow!("ElementFromHandleBuildCache: {e}"))?;
    let cache_ms = t.elapsed().as_secs_f64() * 1e3;
    Ok((arena(root), cache_ms))
}
