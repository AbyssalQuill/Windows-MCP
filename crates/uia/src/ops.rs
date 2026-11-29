//! Element actions, focus, find, text reading and browser helpers.
//! Every function here runs on an MTA pool thread.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Accessibility::*;
use windows::core::{BSTR, Interface};
use wm_core::text::{one_line, quote};
use wm_core::{Rect, win};

use crate::com::{Client, Mta, Var, cached, client, is_dead, take_i32s};
use crate::extract::{self, Filter, PROPS, read_node};
use crate::model::{RawNode, action_for, ct, fmt_num, type_name};
use crate::{BrowserTab, Element, ElementAction, Entry, Inner};

fn elem_req(c: &Client, extra: &[UIA_PROPERTY_ID], patterns: &[UIA_PATTERN_ID]) -> Result<IUIAutomationCacheRequest> {
    let mut props: Vec<UIA_PROPERTY_ID> = PROPS.to_vec();
    props.extend_from_slice(extra);
    let r = extract::cache_request(c, TreeScope_Element, Filter::Control, true, &props)?;
    for &p in patterns {
        unsafe { r.AddPattern(p)? };
    }
    Ok(r)
}

fn prop_cond(c: &Client, p: UIA_PROPERTY_ID, v: Var) -> Result<IUIAutomationCondition> {
    Ok(unsafe { c.uia.CreatePropertyCondition(p, &v.0)? })
}

fn ct_cond(c: &Client, types: &[i32]) -> Result<IUIAutomationCondition> {
    let v: Vec<Option<IUIAutomationCondition>> =
        types.iter().map(|&t| prop_cond(c, UIA_ControlTypePropertyId, Var::from_i32(t)).ok()).collect();
    if v.len() == 1 {
        return v[0].clone().ok_or_else(|| anyhow!("condition"));
    }
    Ok(unsafe { c.uia.CreateOrConditionFromNativeArray(&v)? })
}

fn root_of(c: &Client, hwnd: isize) -> Result<IUIAutomationElement> {
    if !crate::com::responsive(hwnd, crate::com::PROBE_MS) {
        bail!("window 0x{hwnd:X} is not responding");
    }
    unsafe { c.uia.ElementFromHandle(win::hwnd(hwnd)) }.with_context(|| format!("window 0x{hwnd:X} is not accessible"))
}

fn elements(arr: &IUIAutomationElementArray) -> Vec<IUIAutomationElement> {
    let n = unsafe { arr.Length() }.unwrap_or(0);
    (0..n).filter_map(|i| unsafe { arr.GetElement(i) }.ok()).collect()
}

fn to_element(n: &RawNode, id: u32, hwnd: isize) -> Element {
    let rect = n.rect.intersect(&win::virtual_screen());
    Element {
        id,
        name: one_line(&n.name, 200),
        control_type: type_name(n.ct).to_string(),
        action: if n.vscroll && !crate::model::is_interactive_type(n.ct) && n.ct != ct::DOCUMENT {
            "scroll".into()
        } else {
            action_for(n.ct).into()
        },
        rect,
        center: rect.center(),
        window: hwnd,
        window_name: win::window_title(hwnd),
        focused: n.focused,
        scrollable: n.vscroll,
        value: n.value.clone().or_else(|| n.range.map(|r| fmt_num(r.0))),
        automation_id: n.aid.clone(),
    }
}

fn live_rid(e: &IUIAutomationElement) -> Vec<i32> {
    unsafe { e.GetRuntimeId().map(|sa| take_i32s(sa)).unwrap_or_default() }
}

/// Re-acquire a dead element: ElementFromPoint at its centre (RuntimeId
/// must match), else FindFirst by RuntimeId inside its window.
fn reacquire(c: &Client, en: &(Element, Vec<i32>)) -> Result<IUIAutomationElement> {
    let (el, rid) = en;
    if rid.is_empty() {
        bail!("element #{} is no longer available; take a new Snapshot", el.id);
    }
    unsafe {
        if let Ok(e) = c.uia.ElementFromPoint(POINT { x: el.center.x, y: el.center.y })
            && live_rid(&e) == *rid
        {
            return Ok(e);
        }
        let root = root_of(c, el.window)?;
        let cond = prop_cond(c, UIA_RuntimeIdPropertyId, Var::from_i32s(rid))?;
        root.FindFirst(TreeScope_Descendants, &cond)
            .map_err(|_| anyhow!("element #{} is no longer available; take a new Snapshot", el.id))
    }
}

/// Run `f` on the live element for `id`, re-acquiring once if it died.
fn with_live<R>(inner: &Arc<Inner>, id: u32, f: impl Fn(&IUIAutomationElement, &Element) -> Result<R>) -> Result<R> {
    let c = &client()?.0;
    let (el, handle, rid) = {
        let st = inner.state.lock();
        if st.entries.is_empty() {
            bail!("Desktop state is empty. Please call Snapshot first.");
        }
        let e = st
            .entries
            .get((id as usize).wrapping_sub(1))
            .ok_or_else(|| anyhow!("Element id {id} out of range (1..={})", st.entries.len()))?;
        (e.el.clone(), e.handle.clone(), e.rid.clone())
    };
    let dead = |e: &anyhow::Error| e.downcast_ref::<windows::core::Error>().is_some_and(is_dead);
    if let Some(Mta(h)) = &handle {
        match f(h, &el) {
            Err(e) if dead(&e) => {}
            r => return r,
        }
    }
    let en = (el, rid);
    let e = reacquire(c, &en)?;
    let r = f(&e, &en.0);
    if r.is_ok() {
        let mut st = inner.state.lock();
        if let Some(x) = st.entries.get_mut(id as usize - 1) {
            x.handle = Some(Mta(e));
        }
    }
    r
}

fn pat<T: Interface>(e: &IUIAutomationElement, id: UIA_PATTERN_ID) -> Option<T> {
    unsafe { e.GetCurrentPatternAs::<T>(id) }.ok()
}

fn label(el: &Element) -> String {
    format!("{} {}", el.control_type, quote(&el.name))
}

const PATTERN_AVAIL: &[(UIA_PROPERTY_ID, &str)] = &[
    (UIA_IsInvokePatternAvailablePropertyId, "Invoke"),
    (UIA_IsTogglePatternAvailablePropertyId, "Toggle"),
    (UIA_IsExpandCollapsePatternAvailablePropertyId, "ExpandCollapse"),
    (UIA_IsSelectionItemPatternAvailablePropertyId, "SelectionItem"),
    (UIA_IsSelectionPatternAvailablePropertyId, "Selection"),
    (UIA_IsValuePatternAvailablePropertyId, "Value"),
    (UIA_IsRangeValuePatternAvailablePropertyId, "RangeValue"),
    (UIA_IsScrollPatternAvailablePropertyId, "Scroll"),
    (UIA_IsScrollItemPatternAvailablePropertyId, "ScrollItem"),
    (UIA_IsTextPatternAvailablePropertyId, "Text"),
    (UIA_IsWindowPatternAvailablePropertyId, "Window"),
    (UIA_IsLegacyIAccessiblePatternAvailablePropertyId, "LegacyIAccessible"),
];

fn details(c: &Client, e: &IUIAutomationElement, el: &Element) -> Result<String> {
    let mut extra: Vec<UIA_PROPERTY_ID> = PATTERN_AVAIL.iter().map(|p| p.0).collect();
    extra.extend([UIA_ClassNamePropertyId, UIA_FrameworkIdPropertyId, UIA_HelpTextPropertyId, UIA_ProcessIdPropertyId]);
    let req = elem_req(c, &extra, &[])?;
    let ce = unsafe { e.BuildUpdatedCache(&req)? };
    let n = read_node(&ce);
    let str_of = |p| cached(&ce, p).and_then(|v: Var| v.string()).unwrap_or_default();
    let mut s = format!("[#{}] {} {}\n", el.id, type_name(n.ct), quote(&one_line(&n.name, 300)));
    let aid = if n.aid.is_empty() { String::new() } else { format!("  automation id: {}", n.aid) };
    s.push_str(&format!(
        "class: {}  framework: {}{aid}  process id: {}\n",
        str_of(UIA_ClassNamePropertyId),
        str_of(UIA_FrameworkIdPropertyId),
        cached(&ce, UIA_ProcessIdPropertyId).and_then(|v| v.i32()).unwrap_or(0)
    ));
    s.push_str(&format!("rect: {}  center: {}\n", n.rect, n.rect.center()));
    let mut st = vec![if n.enabled { "enabled" } else { "disabled" }];
    for (on, name) in [
        (n.focusable, "focusable"),
        (n.focused, "focused"),
        (n.offscreen, "offscreen"),
        (n.password, "password"),
        (n.selected == Some(true), "selected"),
        (n.modal, "modal"),
    ] {
        if on {
            st.push(name);
        }
    }
    match n.toggle {
        Some(0) => st.push("toggle:off"),
        Some(1) => st.push("toggle:on"),
        Some(2) => st.push("toggle:indeterminate"),
        _ => {}
    }
    match n.expand {
        Some(0) => st.push("collapsed"),
        Some(1) => st.push("expanded"),
        Some(2) => st.push("partially expanded"),
        _ => {}
    }
    s.push_str(&format!("states: {}\n", st.join(", ")));
    if let Some((v, lo, hi)) = n.range {
        s.push_str(&format!("range: {} ({}-{})\n", fmt_num(v), fmt_num(lo), fmt_num(hi)));
    }
    if n.vscroll || n.hscroll {
        s.push_str(&format!("scroll: v {}% h {}%\n", fmt_num(n.vpct.max(0.0)), fmt_num(n.hpct.max(0.0))));
    }
    if !n.accel.is_empty() {
        s.push_str(&format!("shortcut: {}\n", n.accel));
    }
    let help = str_of(UIA_HelpTextPropertyId);
    if !help.is_empty() {
        s.push_str(&format!("help: {}\n", one_line(&help, 300)));
    }
    let avail: Vec<&str> = PATTERN_AVAIL
        .iter()
        .filter(|(p, _)| cached(&ce, *p).and_then(|v| v.bool()).unwrap_or(false))
        .map(|p| p.1)
        .collect();
    s.push_str(&format!("patterns: {}\n", avail.join(", ")));
    let mut text = None;
    if avail.contains(&"Text") && !n.password {
        text = text_of(e, 4001);
    }
    if text.is_none() && !n.password {
        text = n.value.clone();
    }
    if let Some(t) = text.filter(|t| !t.is_empty()) {
        let cut: String = t.chars().take(4000).collect();
        let more = if t.chars().count() > 4000 { "\n... (truncated at 4000 chars)" } else { "" };
        s.push_str(&format!("text:\n{cut}{more}\n"));
    }
    Ok(s.trim_end().to_string())
}

pub fn act(inner: &Arc<Inner>, id: u32, action: ElementAction) -> Result<String> {
    let c = &client()?.0;
    with_live(inner, id, |e, el| unsafe {
        let l = label(el);
        let no = |p: &str| anyhow!("{l} does not support {p}; use Click with id={}", el.id);
        Ok(match &action {
            ElementAction::Get => details(c, e, el)?,
            ElementAction::Invoke => {
                if let Some(p) = pat::<IUIAutomationInvokePattern>(e, UIA_InvokePatternId) {
                    p.Invoke()?;
                    format!("Invoked {l}.")
                } else if let Some(p) = pat::<IUIAutomationTogglePattern>(e, UIA_TogglePatternId) {
                    p.Toggle()?;
                    format!("Toggled {l}.")
                } else if let Some(p) = pat::<IUIAutomationSelectionItemPattern>(e, UIA_SelectionItemPatternId) {
                    p.Select()?;
                    format!("Selected {l}.")
                } else if let Some(p) = pat::<IUIAutomationExpandCollapsePattern>(e, UIA_ExpandCollapsePatternId) {
                    if p.CurrentExpandCollapseState()? == ExpandCollapseState_Expanded {
                        p.Collapse()?;
                        format!("Collapsed {l}.")
                    } else {
                        p.Expand()?;
                        format!("Expanded {l}.")
                    }
                } else if let Some(p) = pat::<IUIAutomationLegacyIAccessiblePattern>(e, UIA_LegacyIAccessiblePatternId)
                    && p.DoDefaultAction().is_ok()
                {
                    format!("Ran the default action of {l}.")
                } else {
                    return Err(no("Invoke"));
                }
            }
            ElementAction::Toggle => {
                let p = pat::<IUIAutomationTogglePattern>(e, UIA_TogglePatternId).ok_or_else(|| no("Toggle"))?;
                // Providers (Chromium) update the state asynchronously: report
                // the expected new state from the state before toggling.
                let before = p.CurrentToggleState().map(|s| s.0);
                p.Toggle()?;
                let s = match before {
                    Ok(0) => " (now on)",
                    Ok(1) => " (now off)",
                    _ => "",
                };
                format!("Toggled {l}{s}.")
            }
            ElementAction::Expand | ElementAction::Collapse => {
                let p = pat::<IUIAutomationExpandCollapsePattern>(e, UIA_ExpandCollapsePatternId)
                    .ok_or_else(|| no("ExpandCollapse"))?;
                if matches!(action, ElementAction::Expand) {
                    p.Expand()?;
                    format!("Expanded {l}.")
                } else {
                    p.Collapse()?;
                    format!("Collapsed {l}.")
                }
            }
            ElementAction::Select { add } => {
                let p = pat::<IUIAutomationSelectionItemPattern>(e, UIA_SelectionItemPatternId)
                    .ok_or_else(|| no("SelectionItem"))?;
                if *add {
                    p.AddToSelection()?;
                    format!("Added {l} to the selection.")
                } else {
                    p.Select()?;
                    format!("Selected {l}.")
                }
            }
            ElementAction::SetValue(v) => {
                if let Some(p) = pat::<IUIAutomationValuePattern>(e, UIA_ValuePatternId) {
                    if p.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(false) {
                        bail!("{l} is read-only");
                    }
                    p.SetValue(&BSTR::from(v.as_str()))?;
                    format!("Set {l} to {}.", quote(&one_line(v, 100)))
                } else if let (Some(p), Ok(x)) =
                    (pat::<IUIAutomationRangeValuePattern>(e, UIA_RangeValuePatternId), v.trim().parse::<f64>())
                {
                    p.SetValue(x)?;
                    format!("Set {l} to {}.", fmt_num(x))
                } else {
                    return Err(no("Value"));
                }
            }
            ElementAction::SetRange(x) => {
                let p =
                    pat::<IUIAutomationRangeValuePattern>(e, UIA_RangeValuePatternId).ok_or_else(|| no("RangeValue"))?;
                let (lo, hi) = (p.CurrentMinimum().unwrap_or(f64::MIN), p.CurrentMaximum().unwrap_or(f64::MAX));
                if *x < lo || *x > hi {
                    bail!("{x} is outside the range of {l} ({}-{})", fmt_num(lo), fmt_num(hi));
                }
                p.SetValue(*x)?;
                format!("Set {l} to {} (range {}-{}).", fmt_num(*x), fmt_num(lo), fmt_num(hi))
            }
            ElementAction::Focus => {
                e.SetFocus()?;
                format!("Focused {l}.")
            }
            ElementAction::ScrollIntoView => {
                let p =
                    pat::<IUIAutomationScrollItemPattern>(e, UIA_ScrollItemPatternId).ok_or_else(|| no("ScrollItem"))?;
                p.ScrollIntoView()?;
                let r = e.CurrentBoundingRectangle().unwrap_or_default();
                let r = Rect::new(r.left, r.top, r.right, r.bottom);
                format!("Scrolled {l} into view; now at {}.", r.center())
            }
        })
    })
}

fn id_or_new(inner: &Arc<Inner>, n: RawNode, handle: IUIAutomationElement, hwnd: isize) -> Element {
    let mut st = inner.state.lock();
    if let Some(id) = st.id_for_rid(&n.rid) {
        let mut el = st.entries[id as usize - 1].el.clone();
        let fresh = to_element(&n, id, hwnd);
        el.rect = fresh.rect;
        el.center = fresh.center;
        el.focused = fresh.focused;
        el.value = fresh.value;
        return el;
    }
    let id = st.entries.len() as u32 + 1;
    let el = to_element(&n, id, hwnd);
    st.entries.push(Entry { el: el.clone(), handle: Some(Mta(handle)), rid: n.rid });
    el
}

pub fn focused(inner: &Arc<Inner>) -> Result<Option<Element>> {
    let c = &client()?.0;
    let req = elem_req(c, &[], &[])?;
    let Ok(e) = (unsafe { c.uia.GetFocusedElementBuildCache(&req) }) else { return Ok(None) };
    let n = read_node(&e);
    let hwnd = win::foreground_window().unwrap_or(0);
    let st = inner.state.lock();
    let id = st.id_for_rid(&n.rid).unwrap_or(0);
    drop(st);
    Ok(Some(to_element(&n, id, hwnd)))
}

pub fn find(inner: &Arc<Inner>, window: Option<isize>, text: &str, limit: usize) -> Result<Vec<Element>> {
    let c = &client()?.0;
    let hwnd = match window {
        Some(h) => h,
        None => win::foreground_window().ok_or_else(|| anyhow!("no foreground window"))?,
    };
    let root = root_of(c, hwnd)?;
    let flags = PropertyConditionFlags(PropertyConditionFlags_IgnoreCase.0 | PropertyConditionFlags_MatchSubstring.0);
    let sc = |p| unsafe { c.uia.CreatePropertyConditionEx(p, &Var::from_str(text).0, flags) };
    // Provider-side traversal dominates; Name-only is only ~15% cheaper than
    // this OR, so keep matching automation ids and values too.
    let any = unsafe {
        c.uia.CreateOrConditionFromNativeArray(&[
            Some(sc(UIA_NamePropertyId)?),
            Some(sc(UIA_AutomationIdPropertyId)?),
            Some(sc(UIA_ValueValuePropertyId)?),
        ])?
    };
    let cond = unsafe { c.uia.CreateAndCondition(&c.control_view, &any)? };
    let req = elem_req(c, &[], &[])?;
    let arr = unsafe { root.FindAllBuildCache(TreeScope_Subtree, &cond, &req)? };
    let mut out = Vec::new();
    for e in elements(&arr) {
        let n = read_node(&e);
        if n.rect.is_empty() || n.offscreen {
            continue;
        }
        out.push(id_or_new(inner, n, e, hwnd));
        if out.len() >= limit.max(1) {
            break;
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------ text

fn clip_chars(s: &str, max: usize, tail: bool) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    if tail {
        let t: String = s.chars().skip(n - max).collect();
        format!("…{t}")
    } else {
        let h: String = s.chars().take(max).collect();
        format!("{h}…")
    }
}

/// Trim trailing spaces per line, drop embedded-object placeholders (U+FFFC,
/// Chromium widgets), collapse blank-line runs, trim leading/trailing blanks
/// (terminal buffers are mostly empty lines).
fn tidy(s: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for l in s.split('\n') {
        let l = l.replace('\u{fffc}', "");
        let t = l.trim_end_matches(['\r', ' ', '\t', '\u{a0}']);
        if t.is_empty() && out.last().is_none_or(|p| p.is_empty()) {
            continue;
        }
        out.push(t.to_string());
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    wm_core::text::clean(&out.join("\n"))
}

fn text_of(e: &IUIAutomationElement, limit: i32) -> Option<String> {
    let tp: IUIAutomationTextPattern = unsafe { e.GetCachedPatternAs(UIA_TextPatternId) }
        .or_else(|_| unsafe { e.GetCurrentPatternAs(UIA_TextPatternId) })
        .ok()?;
    unsafe { tp.DocumentRange().and_then(|r| r.GetText(limit)) }.ok().map(|b| b.to_string().replace("\r\n", "\n").replace('\r', "\n"))
}

/// Text of named Text/Edit/Document nodes in a cached subtree (fallback).
fn subtree_text(c: &Client, root: &IUIAutomationElement) -> Result<String> {
    let req = extract::cache_request(
        c,
        TreeScope_Subtree,
        Filter::Onscreen,
        false,
        &[UIA_NamePropertyId, UIA_ControlTypePropertyId, UIA_ValueValuePropertyId, UIA_IsOffscreenPropertyId, UIA_BoundingRectanglePropertyId, UIA_RuntimeIdPropertyId],
    )?;
    let ce = unsafe { root.BuildUpdatedCache(&req)? };
    let a = extract::arena(ce);
    let mut out: Vec<String> = Vec::new();
    let mut st = vec![0usize];
    while let Some(i) = st.pop() {
        let n = &a.nodes[i];
        let t = match n.ct {
            ct::TEXT | ct::HYPERLINK | ct::HEADER_ITEM | ct::LIST_ITEM | ct::BUTTON if n.children.is_empty() => {
                n.name.trim().to_string()
            }
            ct::TEXT => n.name.trim().to_string(),
            ct::EDIT | ct::DOCUMENT => n.value.clone().unwrap_or_default().trim().to_string(),
            _ => String::new(),
        };
        if !t.is_empty() && out.last() != Some(&t) && !n.offscreen {
            out.push(t);
        }
        st.extend(n.children.iter().rev());
    }
    Ok(out.join("\n"))
}

pub fn window_text(hwnd: isize, max_chars: usize, tail: bool) -> Result<String> {
    let c = &client()?.0;
    let root = root_of(c, hwnd)?;
    let req = extract::cache_request(
        c,
        TreeScope_Element,
        Filter::Control,
        true,
        &[UIA_NamePropertyId, UIA_ControlTypePropertyId, UIA_BoundingRectanglePropertyId, UIA_IsOffscreenPropertyId],
    )?;
    unsafe { req.AddPattern(UIA_TextPatternId)? };
    let cond = prop_cond(c, UIA_IsTextPatternAvailablePropertyId, Var::from_bool(true))?;
    let mut parts = Vec::new();
    if let Ok(arr) = unsafe { root.FindAllBuildCache(TreeScope_Subtree, &cond, &req) } {
        let limit = if tail { -1 } else { (max_chars + 1).min(i32::MAX as usize) as i32 };
        for e in elements(&arr).into_iter().take(8) {
            let off = unsafe { e.CachedIsOffscreen() }.map(|b| b.as_bool()).unwrap_or(false);
            let r = unsafe { e.CachedBoundingRectangle() }.unwrap_or_default();
            if off || r.right <= r.left || r.bottom <= r.top {
                continue;
            }
            if let Some(t) = text_of(&e, limit) {
                let t = tidy(&t);
                if !t.is_empty() {
                    parts.push(t);
                }
            }
        }
    }
    let text = if parts.is_empty() { subtree_text(c, &root)? } else { parts.join("\n\n") };
    Ok(clip_chars(&text, max_chars.max(1), tail))
}

// ------------------------------------------------------------------ browsers

pub struct TabRef {
    pub tab: BrowserTab,
    pub elem: IUIAutomationElement,
}

fn browser_nodes(c: &Client, hwnd: isize, types: &[i32]) -> Result<Vec<(RawNode, IUIAutomationElement)>> {
    let root = root_of(c, hwnd)?;
    let cond = ct_cond(c, types)?;
    let req = elem_req(c, &[], &[])?;
    let arr = unsafe { root.FindAllBuildCache(TreeScope_Descendants, &cond, &req)? };
    Ok(elements(&arr).into_iter().map(|e| (read_node(&e), e)).collect())
}

pub fn browser_tabs(hwnd: isize) -> Result<Vec<TabRef>> {
    let c = &client()?.0;
    let nodes = browser_nodes(c, hwnd, &[ct::TAB_ITEM, ct::DOCUMENT])?;
    let doc = nodes.iter().find(|(n, _)| n.ct == ct::DOCUMENT).map(|(n, _)| n.rect);
    let mut out = Vec::new();
    for (n, e) in nodes {
        if n.ct != ct::TAB_ITEM || n.rect.is_empty() || doc.is_some_and(|d| d.contains_rect(&n.rect)) {
            continue;
        }
        let tab = BrowserTab { index: out.len(), title: one_line(&n.name, 200), selected: n.selected == Some(true), rect: n.rect };
        out.push(TabRef { tab, elem: e });
    }
    Ok(out)
}

pub fn select_tab(hwnd: isize, index: usize) -> Result<String> {
    let tabs = browser_tabs(hwnd)?;
    let n = tabs.len();
    let t = tabs.get(index).ok_or_else(|| anyhow!("Tab index {index} out of range (0..{n})"))?;
    let e = &t.elem;
    let title = quote(&t.tab.title);
    let ok = unsafe {
        pat::<IUIAutomationSelectionItemPattern>(e, UIA_SelectionItemPatternId).is_some_and(|p| p.Select().is_ok())
            || pat::<IUIAutomationInvokePattern>(e, UIA_InvokePatternId).is_some_and(|p| p.Invoke().is_ok())
            || pat::<IUIAutomationLegacyIAccessiblePattern>(e, UIA_LegacyIAccessiblePatternId)
                .is_some_and(|p| p.DoDefaultAction().is_ok())
    };
    if ok {
        Ok(format!("Switched to tab {index} {title}."))
    } else {
        bail!("Tab {index} {title} exposes no select/invoke pattern; click it at {}", t.tab.rect.center())
    }
}

pub fn browser_url(hwnd: isize) -> Result<Option<String>> {
    let c = &client()?.0;
    let nodes = browser_nodes(c, hwnd, &[ct::EDIT, ct::DOCUMENT])?;
    let doc = nodes.iter().find(|(n, _)| n.ct == ct::DOCUMENT).map(|(n, _)| n);
    if let Some(v) = doc.and_then(|d| d.value.clone()).filter(|v| v.contains("://")) {
        return Ok(Some(v));
    }
    let drect = doc.map(|d| d.rect);
    let chrome: Vec<&RawNode> = nodes
        .iter()
        .map(|(n, _)| n)
        .filter(|n| n.ct == ct::EDIT && !n.rect.is_empty() && !drect.is_some_and(|d| d.contains_rect(&n.rect)))
        .collect();
    let pick = chrome
        .iter()
        .find(|n| n.aid == "urlbar-input" || n.name.to_lowercase().contains("address"))
        .or_else(|| chrome.iter().find(|n| n.value.is_some()));
    Ok(pick.and_then(|n| n.value.clone()))
}

pub fn page_text(hwnd: isize, max_chars: usize) -> Result<String> {
    let c = &client()?.0;
    let root = root_of(c, hwnd)?;
    let req = elem_req(c, &[], &[UIA_TextPatternId])?;
    let cond = ct_cond(c, &[ct::DOCUMENT])?;
    let doc = unsafe { root.FindFirstBuildCache(TreeScope_Descendants, &cond, &req) }
        .map_err(|_| anyhow!("No page document found in this window (is it a browser with a page loaded?)"))?;
    let n = read_node(&doc);
    let mut text = text_of(&doc, (max_chars + 1).min(i32::MAX as usize) as i32).map(|t| tidy(&t)).unwrap_or_default();
    if text.is_empty() {
        text = subtree_text(c, &doc)?;
    }
    let text = clip_chars(&text, max_chars.max(1), false);
    let top = if !n.vscroll || n.vpct <= 0.0 { "Reached top" } else { "Scroll up to see more" };
    let bottom = if !n.vscroll || n.vpct >= 100.0 { "Reached bottom" } else { "Scroll down to see more" };
    Ok(format!("{top}\n{text}\n{bottom}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clips_and_tidies() {
        assert_eq!(clip_chars("abcdef", 3, true), "…def");
        assert_eq!(clip_chars("abcdef", 3, false), "abc…");
        assert_eq!(tidy("\n\nPS C:\\>  \r\nok   \n\n\n"), "PS C:\\>\nok");
    }
}
