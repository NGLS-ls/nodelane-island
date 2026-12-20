//! 单步读取窗口顶部的容器和标签栏；不进入网页文档，不按窗口标题或进程匹配。
use super::{CHANGED, Mailbox, Source, intersection};
use crate::taskbar::Changed;
use std::{
    sync::{
        Arc, Mutex, Weak,
        mpsc::{Receiver, SyncSender},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        System::Com::*,
        UI::{Accessibility::*, WindowsAndMessaging::PostMessageW},
    },
    core::{Interface, Result},
};

pub(super) fn container(kind: UIA_CONTROLTYPE_ID) -> bool {
    [
        UIA_PaneControlTypeId,
        UIA_GroupControlTypeId,
        UIA_CustomControlTypeId,
        UIA_TitleBarControlTypeId,
        UIA_ToolBarControlTypeId,
        UIA_WindowControlTypeId,
        UIA_TabControlTypeId,
    ]
    .contains(&kind)
}

pub(super) fn tab_close(tab: RECT, button: RECT, label: &str) -> bool {
    if intersection(tab, button) != Some(button) || tab == button {
        return false;
    }
    let width = button.right.saturating_sub(button.left);
    let height = button.bottom.saturating_sub(button.top);
    if width > height.saturating_mul(2) || height > width.saturating_mul(2) {
        return false;
    }
    let label = label.trim();
    [
        "Close",
        "Close tab",
        "CloseTab",
        "TabCloseButton",
        "关闭",
        "关闭标签页",
        "关闭选项卡",
        "關閉",
        "關閉分頁",
        "關閉索引標籤",
    ]
    .iter()
    .any(|name| label.eq_ignore_ascii_case(name))
}

/// 有些文档栏只把当前文档的关闭按钮暴露在普通分组中。
/// 按右侧内距为同排相邻的等宽分组留位，避免读取文档名或依赖悬停。
#[derive(Default)]
pub(super) struct DocumentRow {
    groups: Vec<RECT>,
    sample: Option<(RECT, RECT)>,
}

impl DocumentRow {
    pub(super) fn group(&mut self, band: RECT, r: RECT, button: Option<RECT>) {
        let h = r.bottom.saturating_sub(r.top);
        let w = r.right.saturating_sub(r.left);
        if !(18..=128).contains(&h)
            || !(2 * h..=12 * h).contains(&w)
            || !(0..=h / 2).contains(&r.top.saturating_sub(band.top))
            || intersection(band, r) != Some(r)
        {
            return;
        }
        self.groups.push(r);
        let Some(b) = button.filter(|&b| intersection(r, b) == Some(b)) else {
            return;
        };
        let size = b.right - b.left;
        if (h / 4..=h / 2).contains(&size)
            && (b.bottom - b.top - size).abs() <= 2
            && r.right - b.right <= h / 2
            && ((b.top - r.top) - (r.bottom - b.bottom)).abs() <= h / 5
        {
            self.sample = Some((r, b));
        }
    }
    pub(super) fn collect(&mut self, out: &mut Vec<RECT>) -> bool {
        let Some((tab, b)) = self.sample else {
            return false;
        };
        self.groups.retain(|t| {
            t.top == tab.top
                && t.bottom == tab.bottom
                && ((t.right - t.left) - (tab.right - tab.left)).abs() <= 2
        });
        self.groups.sort_unstable_by_key(|r| r.left);
        let Some(i) = self.groups.iter().position(|&t| t == tab) else {
            return false;
        };
        let mut start = i;
        let mut end = i + 1;
        while start > 0
            && self.groups[start]
                .left
                .abs_diff(self.groups[start - 1].right)
                <= 2
        {
            start -= 1;
        }
        while end < self.groups.len()
            && self.groups[end].left.abs_diff(self.groups[end - 1].right) <= 2
        {
            end += 1;
        }
        for t in &self.groups[start..end] {
            let right = t.right - (tab.right - b.right);
            out.push(RECT {
                left: right - (b.right - b.left),
                right,
                ..b
            });
        }
        true
    }
}

struct Scan<'a> {
    walker: &'a IUIAutomationTreeWalker,
    cache: &'a IUIAutomationCacheRequest,
    band: RECT,
    remaining: usize,
    deadline: Instant,
    strip: Option<IUIAutomationElement>,
    buttons: Vec<RECT>,
}

impl Scan<'_> {
    fn children(
        &mut self,
        parent: &IUIAutomationElement,
        depth: u8,
        tab: Option<RECT>,
    ) -> Option<RECT> {
        if depth == 0 {
            return None;
        }
        let mut previous: Option<IUIAutomationElement> = None;
        let mut row = DocumentRow::default();
        let mut direct = None;
        // SAFETY: 逐个读取当前 MTA 的元素；只有标签内的按钮才读标识和名称。
        unsafe {
            while self.remaining > 0 && Instant::now() < self.deadline {
                self.remaining -= 1;
                let next = if let Some(prev) = &previous {
                    self.walker
                        .GetNextSiblingElementBuildCache(prev, self.cache)
                } else {
                    self.walker
                        .GetFirstChildElementBuildCache(parent, self.cache)
                };
                let Ok(node) = next else {
                    break;
                };
                let node = &*previous.insert(node);
                let (Ok(kind), Ok(bounds)) =
                    (node.CachedControlType(), node.CachedBoundingRectangle())
                else {
                    continue;
                };
                if node.CachedIsOffscreen().is_ok_and(|v| v.as_bool())
                    || (bounds != RECT::default() && intersection(self.band, bounds).is_none())
                {
                    continue;
                }
                if kind == UIA_TabItemControlTypeId && intersection(self.band, bounds).is_some() {
                    self.children(node, depth - 1, Some(bounds));
                } else if kind == UIA_ButtonControlTypeId {
                    direct = Some(bounds);
                    if let Some(tab) = tab
                        && intersection(self.band, bounds) == Some(bounds)
                        && (node
                            .CurrentAutomationId()
                            .is_ok_and(|id| tab_close(tab, bounds, &id.to_string()))
                            || node
                                .CurrentName()
                                .is_ok_and(|name| tab_close(tab, bounds, &name.to_string())))
                    {
                        self.buttons.push(bounds);
                    }
                } else if container(kind) {
                    if kind == UIA_TabControlTypeId {
                        self.strip.get_or_insert_with(|| node.clone());
                    }
                    let child = self.children(node, depth - 1, tab);
                    if tab.is_none() && kind == UIA_GroupControlTypeId {
                        row.group(self.band, bounds, child);
                    }
                }
            }
        }
        if row.collect(&mut self.buttons) {
            self.strip.get_or_insert_with(|| parent.clone());
        }
        direct
    }
}

// 标签栏常在增删动画开始时就发完通知。等静默后读最终坐标；连续变更时先采样，
// 返回 true 表示刚消费的通知仍需一次收尾，避免停在动画中途。
pub(super) fn settle_tabs(rx: &Receiver<()>, quiet: Duration, current: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + 2 * quiet;
    while rx.recv_timeout(quiet).is_ok() && current() {
        if Instant::now() >= deadline {
            return true;
        }
    }
    false
}

pub(super) fn watch(
    mailbox: Arc<Mutex<Mailbox>>,
    wake: Weak<SyncSender<()>>,
    rx: Receiver<()>,
    target: HWND,
) -> Result<()> {
    // SAFETY: 订阅与释放均在此 MTA 内完成；回调只唤醒容量为一的通道。
    unsafe {
        let uia: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        uia.SetConnectionTimeout(300)?;
        uia.SetTransactionTimeout(200)?;
        let walker = uia.RawViewWalker()?;
        let cache = uia.CreateCacheRequest()?;
        for id in [
            UIA_ControlTypePropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsOffscreenPropertyId,
        ] {
            cache.AddProperty(id)?;
        }
        let structure: IUIAutomationStructureChangedEventHandler = Changed(wake).into();
        let property: IUIAutomationPropertyChangedEventHandler = structure.cast()?;
        let remove = |strip: &IUIAutomationElement| {
            let _ = uia.RemoveStructureChangedEventHandler(strip, &structure);
            let _ = uia.RemovePropertyChangedEventHandler(strip, &property);
        };
        let mut subscribed: Vec<((usize, u32), IUIAutomationElement)> = Vec::new();
        let state = || mailbox.lock().unwrap_or_else(|e| e.into_inner());
        let mut scanned = None;
        let mut pending = false;
        while pending || rx.recv().is_ok() {
            // 只有窗口请求才换代。同代只复核已订阅的标签栏，切窗或停用时打断等待。
            let current = || scanned == Some(state().generation);
            let busy = current() && settle_tabs(&rx, Duration::from_millis(230), current);
            if !current() {
                std::thread::sleep(Duration::from_millis(100));
                let _ = rx.try_recv();
            }
            let (generation, sources) = {
                let state = state();
                (state.generation, state.sources.clone())
            };
            let tabs_only = scanned.replace(generation) == Some(generation);
            subscribed.retain(|(owner, strip)| {
                if sources.iter().any(|s| (s.hwnd, s.pid) == *owner) {
                    return true;
                }
                remove(strip);
                false
            });
            for source in sources {
                let owner = (source.hwnd, source.pid);
                let slot = subscribed.iter().position(|(s, _)| *s == owner);
                if tabs_only && slot.is_none() {
                    continue;
                }
                if state().generation != generation {
                    break;
                }
                if Source::lookup(source.hwnd) != Some(source) {
                    continue;
                }
                let hwnd = HWND(source.hwnd as *mut _);
                let mut band = source.window;
                band.bottom = band.bottom.min(band.top.saturating_add(256));
                let mut scan = Scan {
                    walker: &walker,
                    cache: &cache,
                    band,
                    remaining: 384,
                    deadline: Instant::now() + Duration::from_millis(500),
                    strip: None,
                    buttons: Vec::new(),
                };
                let Ok(root) = uia.ElementFromHandle(hwnd) else {
                    continue;
                };
                scan.children(&root, 12, None);
                // 超时或预算用尽不代表已确认标签消失。
                if scan.buttons.is_empty()
                    && (scan.remaining == 0 || Instant::now() >= scan.deadline)
                {
                    continue;
                }
                if state().generation != generation {
                    continue;
                }
                let same = slot
                    .map(|i| &subscribed[i].1)
                    .zip(scan.strip.as_ref())
                    .is_some_and(|(a, b)| uia.CompareElements(a, b).is_ok_and(|v| v.as_bool()));
                if !same {
                    if let Some(i) = slot {
                        remove(&subscribed.swap_remove(i).1);
                    }
                    if let Some(strip) = scan.strip {
                        let changes = uia.AddStructureChangedEventHandler(
                            &strip,
                            TreeScope_Subtree,
                            None,
                            &structure,
                        );
                        // 部分标签栏增删时不报结构变化，后台新增甚至只报启用变化。
                        // 文档分组的父节点可能覆盖整个窗口，额外两项只订阅真实标签栏。
                        let fields = [
                            UIA_BoundingRectanglePropertyId,
                            UIA_IsOffscreenPropertyId,
                            UIA_SelectionItemIsSelectedPropertyId,
                            UIA_IsEnabledPropertyId,
                        ];
                        let tab = strip
                            .CachedControlType()
                            .is_ok_and(|k| k == UIA_TabControlTypeId);
                        let properties = uia.AddPropertyChangedEventHandlerNativeArray(
                            &strip,
                            TreeScope_Subtree,
                            None,
                            &property,
                            if tab { &fields } else { &fields[..2] },
                        );
                        if changes.is_ok() || properties.is_ok() {
                            subscribed.push((owner, strip));
                        }
                    }
                }
                if Source::lookup(source.hwnd) == Some(source) {
                    state().publish(generation, source, scan.buttons, || {
                        PostMessageW(Some(target), CHANGED, WPARAM(0), LPARAM(0)).is_ok()
                    });
                }
            }
            // 容量一的通道可能把标签通知并入窗口请求。换代后统一复核一次，
            // 也覆盖首次扫描到订阅之间的空档；同代换了元素身份也不重复触发。
            pending = !subscribed.is_empty() && (!tabs_only || busy);
        }
        for (_, strip) in subscribed {
            remove(&strip);
        }
    }
    Ok(())
}
