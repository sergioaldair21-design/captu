//! Balanced UI Automation sub-panel enrichment for Window capture mode.
//!
//! Chromium/Electron browsers and modern UI toolkits often expose only one
//! top-level `HWND`, so Win32 child enumeration cannot distinguish the tab
//! content viewport from the tab strip and address bar. This module performs a
//! fast, bounded UI Automation walk of the visible top-level windows to add
//! meaningful structural panels (such as `Document`, `Pane`, `List`, `Tree`,
//! `ToolBar`, and large `Custom` containers) without descending into DOM nodes
//! or tiny buttons.

use crate::control::uia::{responsive, ComGuard};
use jiffshot_capture::targets::{Target, Targets};
use jiffshot_capture::Rect;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND as WinHwnd;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Accessibility::*;

pub(crate) const MIN_PANEL_WIDTH: i32 = 80;
pub(crate) const MIN_PANEL_HEIGHT: i32 = 60;
pub(crate) const MIN_PANEL_AREA: i64 = 10_000;
pub(crate) const MIN_EDGE_INSET: i32 = 16;

const MIN_CUSTOM_WIDTH: i32 = 120;
const MIN_CUSTOM_HEIGHT: i32 = 80;
const DUPLICATE_EDGE_TOLERANCE: i32 = 8;

const MAX_WINDOWS: usize = 6;
const MAX_RAW_DEPTH: usize = 12;
const MAX_KEPT_DEPTH: u32 = 2;
const MAX_PANELS_PER_WINDOW: usize = 32;
const MAX_CHILDREN_TO_RECURSE: i32 = 40;
const TOTAL_BUDGET: Duration = Duration::from_millis(120);
const PER_WINDOW_BUDGET: Duration = Duration::from_millis(70);
const RESPONSIVE_WAIT: Duration = Duration::from_millis(25);
const MIN_TOP_WINDOW_WIDTH: i32 = 160;
const MIN_TOP_WINDOW_HEIGHT: i32 = 120;

const SKIP_CLASSES: &[&str] = &["Shell_TrayWnd", "Shell_SecondaryTrayWnd"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelRole {
    LeafPanel,
    Container,
    CustomContainer,
    Ignore,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PanelCandidate {
    pub hwnd: isize,
    pub process_id: u32,
    pub rect: Rect,
    pub title: String,
    pub class: String,
    /// Relative nesting depth within the top-level window (1 or 2).
    pub depth: u32,
    /// Index into the window's added candidates slice (`None` = direct child of top-level).
    pub parent_candidate: Option<usize>,
}

fn role_for_control_type(type_id: i32) -> PanelRole {
    match type_id {
        t if t == UIA_DocumentControlTypeId.0
            || t == UIA_ListControlTypeId.0
            || t == UIA_TreeControlTypeId.0
            || t == UIA_TableControlTypeId.0
            || t == UIA_DataGridControlTypeId.0
            || t == UIA_ToolBarControlTypeId.0 =>
        {
            PanelRole::LeafPanel
        }
        t if t == UIA_WindowControlTypeId.0
            || t == UIA_PaneControlTypeId.0
            || t == UIA_GroupControlTypeId.0
            || t == UIA_TabControlTypeId.0 =>
        {
            PanelRole::Container
        }
        t if t == UIA_CustomControlTypeId.0 => PanelRole::CustomContainer,
        _ => PanelRole::Ignore,
    }
}

/// Returns true when `child` is large enough to be a useful capture target and
/// differs from `parent` by at least `MIN_EDGE_INSET` on at least one edge.
/// Checking edges rather than area ratio preserves browser tab viewports that
/// occupy ~90-94% of the window below the tab strip and address bar.
pub(crate) fn is_functional_subpanel(child: Rect, parent: Rect) -> bool {
    if child.width < MIN_PANEL_WIDTH || child.height < MIN_PANEL_HEIGHT {
        return false;
    }
    if (child.width as i64) * (child.height as i64) < MIN_PANEL_AREA {
        return false;
    }
    (child.x - parent.x).abs() >= MIN_EDGE_INSET
        || (child.y - parent.y).abs() >= MIN_EDGE_INSET
        || (child.right() - parent.right()).abs() >= MIN_EDGE_INSET
        || (child.bottom() - parent.bottom()).abs() >= MIN_EDGE_INSET
}

pub(crate) fn is_near_duplicate(a: Rect, b: Rect) -> bool {
    (a.x - b.x).abs() <= DUPLICATE_EDGE_TOLERANCE
        && (a.y - b.y).abs() <= DUPLICATE_EDGE_TOLERANCE
        && (a.right() - b.right()).abs() <= DUPLICATE_EDGE_TOLERANCE
        && (a.bottom() - b.bottom()).abs() <= DUPLICATE_EDGE_TOLERANCE
}

fn default_label(type_id: i32) -> &'static str {
    match type_id {
        t if t == UIA_DocumentControlTypeId.0 => "Content",
        t if t == UIA_ListControlTypeId.0 => "List",
        t if t == UIA_TreeControlTypeId.0 => "Tree",
        t if t == UIA_TableControlTypeId.0 => "Table",
        t if t == UIA_DataGridControlTypeId.0 => "Grid",
        t if t == UIA_ToolBarControlTypeId.0 => "Toolbar",
        t if t == UIA_TabControlTypeId.0 => "Tabs",
        t if t == UIA_GroupControlTypeId.0 => "Group",
        _ => "Panel",
    }
}

/// Selects up to `MAX_WINDOWS` visible, non-occluded top-level window indices,
/// prioritizing the window under `cursor`.
fn pick_top_level_windows(targets: &Targets, cursor: (i32, i32)) -> Vec<usize> {
    let mut top_indices = Vec::new();
    let mut occluders: Vec<Rect> = Vec::new();
    for (idx, t) in targets.list.iter().enumerate() {
        if t.depth != 0 {
            continue;
        }
        let fully_covered = occluders.iter().any(|o| {
            o.x <= t.rect.x
                && o.y <= t.rect.y
                && o.right() >= t.rect.right()
                && o.bottom() >= t.rect.bottom()
        });
        if !fully_covered
            && !SKIP_CLASSES.contains(&t.class.as_str())
            && t.rect.width >= MIN_TOP_WINDOW_WIDTH
            && t.rect.height >= MIN_TOP_WINDOW_HEIGHT
        {
            top_indices.push(idx);
        }
        occluders.push(t.rect);
    }

    if let Some(pos) = top_indices
        .iter()
        .position(|&idx| targets.list[idx].rect.contains(cursor.0, cursor.1))
    {
        let under_cursor = top_indices.remove(pos);
        top_indices.insert(0, under_cursor);
    }
    top_indices.truncate(MAX_WINDOWS);
    top_indices
}

struct WalkCtx {
    walker_root: Rect,
    desktop: Rect,
    hwnd: isize,
    process_id: u32,
    deadline: Instant,
    all_condition: IUIAutomationCondition,
    cache_request: IUIAutomationCacheRequest,
    existing_rects: Vec<Rect>,
    out: Vec<PanelCandidate>,
}

impl WalkCtx {
    fn is_duplicate(&self, rect: Rect) -> bool {
        self.existing_rects
            .iter()
            .any(|&r| is_near_duplicate(r, rect))
            || self.out.iter().any(|c| is_near_duplicate(c.rect, rect))
    }

    fn visit(
        &mut self,
        elem: &IUIAutomationElement,
        raw_depth: usize,
        kept_depth: u32,
        kept_parent_rect: Rect,
        kept_parent_candidate: Option<usize>,
    ) {
        if raw_depth >= MAX_RAW_DEPTH
            || self.out.len() >= MAX_PANELS_PER_WINDOW
            || Instant::now() >= self.deadline
        {
            return;
        }
        // SAFETY: COM calls on live UIA objects owned by this worker thread.
        let children = unsafe {
            let Ok(found) =
                elem.FindAllBuildCache(TreeScope_Children, &self.all_condition, &self.cache_request)
            else {
                return;
            };
            let count = found.Length().unwrap_or(0);
            if count <= 0 || count > MAX_CHILDREN_TO_RECURSE {
                return;
            }
            (0..count)
                .filter_map(|i| found.GetElement(i).ok())
                .collect::<Vec<_>>()
        };

        for child in children {
            if self.out.len() >= MAX_PANELS_PER_WINDOW || Instant::now() >= self.deadline {
                return;
            }
            // SAFETY: cached reads populated by `cache_request`.
            let (type_id, offscreen, raw_rect, name) = unsafe {
                let type_id = child.CachedControlType().map(|t| t.0).unwrap_or(0);
                let offscreen = child
                    .CachedIsOffscreen()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                let rect = child
                    .CachedBoundingRectangle()
                    .map(|r| Rect::from_ltrb(r.left, r.top, r.right, r.bottom))
                    .unwrap_or_default();
                let name = child
                    .CachedName()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                (type_id, offscreen, rect, name)
            };
            if offscreen || raw_rect.is_empty() {
                continue;
            }
            let role = role_for_control_type(type_id);
            if role == PanelRole::Ignore {
                continue;
            }
            let Some(rect) = raw_rect
                .intersect(self.walker_root)
                .and_then(|r| r.intersect(self.desktop))
            else {
                continue;
            };
            if rect.width < MIN_PANEL_WIDTH || rect.height < MIN_PANEL_HEIGHT {
                continue;
            }

            let meets_custom = role != PanelRole::CustomContainer
                || (rect.width >= MIN_CUSTOM_WIDTH && rect.height >= MIN_CUSTOM_HEIGHT);
            let distinct = meets_custom && is_functional_subpanel(rect, kept_parent_rect);

            let (next_kept_depth, next_parent_rect, next_parent_candidate) =
                if distinct && kept_depth < MAX_KEPT_DEPTH && !self.is_duplicate(rect) {
                    let title = if name.trim().is_empty() {
                        default_label(type_id).to_owned()
                    } else {
                        name.trim().to_owned()
                    };
                    let idx = self.out.len();
                    self.out.push(PanelCandidate {
                        hwnd: self.hwnd,
                        process_id: self.process_id,
                        rect,
                        title,
                        class: "UIAPanel".to_owned(),
                        depth: kept_depth + 1,
                        parent_candidate: kept_parent_candidate,
                    });
                    (kept_depth + 1, rect, Some(idx))
                } else {
                    // Wrapper/full-size container: look through it without incrementing kept depth.
                    (kept_depth, kept_parent_rect, kept_parent_candidate)
                };

            if role != PanelRole::LeafPanel && next_kept_depth <= MAX_KEPT_DEPTH {
                self.visit(
                    &child,
                    raw_depth + 1,
                    next_kept_depth,
                    next_parent_rect,
                    next_parent_candidate,
                );
            }
        }
    }
}

fn collect_existing_rects_for_top(targets: &Targets, top_idx: usize) -> Vec<Rect> {
    let mut rects = vec![targets.list[top_idx].rect];
    for t in &targets.list[top_idx + 1..] {
        if t.depth == 0 {
            break;
        }
        rects.push(t.rect);
    }
    rects
}

fn walk_windows(
    targets_snapshot: Vec<(usize, isize, u32, Rect, Vec<Rect>)>,
    desktop: Rect,
) -> Vec<(usize, Vec<PanelCandidate>)> {
    let total_deadline = Instant::now() + TOTAL_BUDGET;
    let mut additions = Vec::new();
    let _com = ComGuard::enter_mta();
    // SAFETY: COM MTA initialized above; all UIA objects drop before `_com`.
    let setup = unsafe {
        let automation: IUIAutomation =
            match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
                Ok(a) => a,
                Err(_) => return additions,
            };
        let Ok(all_condition) = automation.CreateTrueCondition() else {
            return additions;
        };
        let Ok(cache_request) = automation.CreateCacheRequest() else {
            return additions;
        };
        for prop in [
            UIA_BoundingRectanglePropertyId,
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_IsOffscreenPropertyId,
        ] {
            if cache_request.AddProperty(prop).is_err() {
                return additions;
            }
        }
        let _ = cache_request.SetTreeFilter(&all_condition);
        (automation, all_condition, cache_request)
    };
    let (automation, all_condition, cache_request) = setup;

    for (top_idx, hwnd, process_id, top_rect, existing_rects) in targets_snapshot {
        let now = Instant::now();
        if now >= total_deadline {
            break;
        }
        if !responsive(hwnd, RESPONSIVE_WAIT) {
            continue;
        }
        let window_deadline = (now + PER_WINDOW_BUDGET).min(total_deadline);
        // SAFETY: `hwnd` is a live top-level window handle enumerated just moments ago.
        let Ok(root_elem) = (unsafe { automation.ElementFromHandle(WinHwnd(hwnd as *mut _)) })
        else {
            continue;
        };
        let mut ctx = WalkCtx {
            walker_root: top_rect,
            desktop,
            hwnd,
            process_id,
            deadline: window_deadline,
            all_condition: all_condition.clone(),
            cache_request: cache_request.clone(),
            existing_rects,
            out: Vec::new(),
        };
        ctx.visit(&root_elem, 0, 0, top_rect, None);
        if !ctx.out.is_empty() {
            additions.push((top_idx, ctx.out));
        }
    }
    additions
}

/// Enriches `targets` with balanced UI Automation sub-panels for the visible
/// top-level windows, preserving z-order and keeping total latency bounded.
pub(crate) fn enrich_targets(targets: &mut Targets, desktop: Rect, cursor: (i32, i32)) {
    let selected = pick_top_level_windows(targets, cursor);
    if selected.is_empty() {
        return;
    }
    let snapshot: Vec<_> = selected
        .into_iter()
        .map(|top_idx| {
            let t = &targets.list[top_idx];
            let existing = collect_existing_rects_for_top(targets, top_idx);
            (top_idx, t.hwnd, t.process_id, t.rect, existing)
        })
        .collect();

    let additions = std::thread::Builder::new()
        .name("captu-uia-panels".into())
        .spawn(move || walk_windows(snapshot, desktop))
        .ok()
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    if !additions.is_empty() {
        merge_panels(targets, additions);
    }
}

/// Rebuilds `targets.list` in a single pass, inserting each top-level window's
/// new UIA panels immediately after its existing children while keeping z-order
/// and remapping `parent` indices accurately.
pub(crate) fn merge_panels(targets: &mut Targets, mut additions: Vec<(usize, Vec<PanelCandidate>)>) {
    additions.sort_by_key(|(top_idx, _)| *top_idx);
    let mut add_iter = additions.into_iter().peekable();
    let old = std::mem::take(&mut targets.list);
    let mut new_list: Vec<Target> = Vec::with_capacity(old.len() + 32);
    let mut remap: Vec<usize> = vec![0; old.len()];

    let mut i = 0;
    while i < old.len() {
        let top_old = i;
        let top_new = new_list.len();
        remap[top_old] = top_new;
        let mut top = old[top_old].clone();
        top.parent = None;
        new_list.push(top);
        i += 1;

        while i < old.len() && old[i].depth != 0 {
            let child_new = new_list.len();
            remap[i] = child_new;
            let mut child = old[i].clone();
            child.parent = child.parent.map(|p| remap[p]);
            new_list.push(child);
            i += 1;
        }

        if let Some((_, panels)) = add_iter.next_if(|(idx, _)| *idx == top_old) {
            let base = new_list.len();
            for c in panels {
                let parent = Some(match c.parent_candidate {
                    Some(p) => base + p,
                    None => top_new,
                });
                new_list.push(Target {
                    hwnd: c.hwnd,
                    rect: c.rect,
                    title: c.title,
                    class: c.class,
                    process_id: c.process_id,
                    depth: c.depth,
                    parent,
                });
            }
        }
    }
    targets.list = new_list;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(hwnd: isize, rect: Rect, title: &str, depth: u32, parent: Option<usize>) -> Target {
        Target {
            hwnd,
            rect,
            title: title.into(),
            class: "Test".into(),
            process_id: 1,
            depth,
            parent,
        }
    }

    #[test]
    fn chrome_like_document_viewport_is_kept_despite_large_area_and_wrappers_skipped() {
        let window = Rect::new(0, 0, 1920, 1032);
        let wrapper = Rect::new(0, 0, 1920, 1032);
        let slight_wrapper = Rect::new(4, 4, 1912, 1024);
        let document = Rect::new(0, 88, 1920, 944);
        let tiny_button = Rect::new(10, 10, 28, 28);
        let small_badge = Rect::new(10, 10, 100, 60);

        assert!(!is_functional_subpanel(wrapper, window));
        assert!(!is_functional_subpanel(slight_wrapper, window));
        assert!(is_functional_subpanel(document, window));
        assert!(!is_functional_subpanel(tiny_button, window));
        assert!(!is_functional_subpanel(small_badge, window));
    }

    #[test]
    fn merge_panels_preserves_z_order_and_remaps_parent_indices() {
        let mut targets = Targets {
            list: vec![
                target(1, Rect::new(0, 0, 500, 800), "Browser", 0, None),
                target(2, Rect::new(600, 100, 500, 400), "Notepad", 0, None),
                target(3, Rect::new(608, 132, 484, 360), "Edit", 1, Some(1)),
            ],
        };
        let additions = vec![(
            0,
            vec![
                PanelCandidate {
                    hwnd: 1,
                    process_id: 1,
                    rect: Rect::new(0, 88, 500, 712),
                    title: "Web Content".into(),
                    class: "UIAPanel".into(),
                    depth: 1,
                    parent_candidate: None,
                },
                PanelCandidate {
                    hwnd: 1,
                    process_id: 1,
                    rect: Rect::new(0, 88, 200, 712),
                    title: "Sidebar".into(),
                    class: "UIAPanel".into(),
                    depth: 2,
                    parent_candidate: Some(0),
                },
            ],
        )];

        merge_panels(&mut targets, additions);

        // Browser is index 0, Web Content is 1, Sidebar is 2, Notepad is 3, Edit is 4 (parent remapped to 3).
        assert_eq!(targets.list.len(), 5);
        assert_eq!(targets.list[1].parent, Some(0));
        assert_eq!(targets.list[2].parent, Some(1));
        assert_eq!(targets.list[3].title, "Notepad");
        assert_eq!(targets.list[4].title, "Edit");
        assert_eq!(targets.list[4].parent, Some(3));

        // Hit-testing finds the sidebar inside Browser and Edit inside Notepad.
        assert_eq!(targets.hit(50, 200, 0), Some(2));
        assert_eq!(targets.hit(50, 200, 1), Some(1));
        assert_eq!(targets.hit(50, 200, 2), Some(0));
        assert_eq!(targets.hit(700, 200, 0), Some(4));
        assert_eq!(targets.hit(700, 200, 1), Some(3));
    }
}
