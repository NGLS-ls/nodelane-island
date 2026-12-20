use crate::keyboard::Statuses;
use crate::{Error, HotkeyStatus};
use island_core::{Hotkey, activity::HostCommand, hotkey::Bindings, stage::Input};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, ThreadId},
};
use windows::{
    Win32::{
        Foundation::HANDLE,
        System::Threading::{CreateEventW, ResetEvent, SetEvent},
    },
    core::PCWSTR,
};

pub(crate) const CAPACITY: usize = 64;

/// Background producers may wait for space. The UI only drains the bounded queue.
#[derive(Clone)]
pub struct InputSender {
    queue: SyncSender<Message>,
    wake: Arc<Wake>,
    pub(crate) hotkey_input: u64,
}

pub(crate) enum Message {
    Input(Input),
    ReserveHotkey(Arc<str>, Hotkey, SyncSender<Result<HotkeyStatus, Error>>),
    FinishHotkeys(Option<Bindings>),
}

#[derive(Default)]
struct HotkeyState {
    status: Arc<Statuses>,
    captured: Option<(u64, Hotkey)>,
    notify: Option<Weak<dyn Fn() + Send + Sync>>,
}

struct DisplayState {
    generation: u64,
    notify: Option<Weak<dyn Fn() + Send + Sync>>,
}

struct Wake {
    event: OwnedHandle,
    ui: ThreadId,
    quitting: AtomicBool,
    hotkey: Mutex<HotkeyState>,
    displays: Mutex<DisplayState>,
    monitor_point: Arc<Mutex<(i32, i32)>>,
}

impl Wake {
    fn signal(&self) -> Result<(), Error> {
        // SAFETY: The shared event stays live for the duration of SetEvent.
        unsafe { SetEvent(HANDLE(self.event.as_raw_handle()))? };
        Ok(())
    }
}

impl InputSender {
    pub fn hotkey_status(&self) -> Arc<Statuses> {
        self.wake
            .hotkey
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }

    pub fn captured_hotkey(&self) -> Option<(u64, Hotkey)> {
        self.wake
            .hotkey
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .captured
    }

    /// 在偏好窗口存续期间订阅注册状态变化。新订阅替换旧订阅，回调在 UI 线程只负责唤醒。
    #[must_use = "保留订阅直至偏好窗口关闭"]
    pub fn subscribe_hotkey(
        &self,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> impl Drop + Send + Sync + 'static {
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(notify);
        self.wake
            .hotkey
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notify = Some(Arc::downgrade(&notify));
        notify
    }

    pub fn display_generation(&self) -> u64 {
        self.wake
            .displays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// 在偏好窗口存续期间订阅显示器拓扑变化。新订阅替换旧订阅，回调在 UI 线程只负责唤醒。
    #[must_use = "保留订阅直至偏好窗口关闭"]
    pub fn subscribe_displays(
        &self,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> impl Drop + Send + Sync + 'static {
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(notify);
        self.wake
            .displays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notify = Some(Arc::downgrade(&notify));
        notify
    }

    /// 仅限后台线程。与配置热改按同一队列顺序注册，独立应答避免读到下一次请求的结果。
    pub fn reserve_hotkey(&self, key: Arc<str>, binding: Hotkey) -> Result<HotkeyStatus, Error> {
        if thread::current().id() == self.wake.ui {
            return Err(Error::Check(
                "cannot wait for hotkey registration on the UI thread",
            ));
        }
        if self.wake.quitting.load(Ordering::Acquire) {
            return Err(Error::Check("UI shutting down"));
        }
        let (reply, result) = mpsc::sync_channel(1);
        self.enqueue(Message::ReserveHotkey(key, binding, reply))?;
        let status = result
            .recv()
            .map_err(|_| Error::Check("UI input queue closed"))??;
        // 静态操作允许离线设置；活动在确认后退役时不能接管原命令的键。
        if status == HotkeyStatus::Disabled {
            return Err(Error::Check("活动暂未发布，请重新选择"));
        }
        Ok(status)
    }

    /// 受理后一次性切换所有路由；受理失败只撤销预注册，不重放可能已经过期的配置。
    pub fn finish_hotkeys(&self, config: Option<Bindings>) -> Result<(), Error> {
        self.enqueue(Message::FinishHotkeys(config))
    }

    /// 当前目标显示器工作区内的物理屏幕点，可直接用于 MonitorFromPoint。
    pub fn monitor_point(&self) -> (i32, i32) {
        *self
            .wake
            .monitor_point
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn send(&self, input: Input) -> Result<(), Error> {
        self.enqueue(Message::Input(input))
    }

    fn enqueue(&self, input: Message) -> Result<(), Error> {
        self.queue
            .send(input)
            .map_err(|_| Error::Check("UI input queue closed"))?;
        self.wake.signal()
    }

    /// Wake this UI loop and request orderly shutdown, even if the input queue is full.
    pub fn quit(&self) -> Result<(), Error> {
        self.wake.quitting.store(true, Ordering::Release);
        self.wake.signal()
    }
}

pub(crate) struct InputReceiver {
    queue: Receiver<Message>,
    wake: Arc<Wake>,
}

impl InputReceiver {
    pub fn batch(&self, batch: &mut Vec<Message>) -> Result<(), Error> {
        // 先复位再取一整个邮箱：此前入队的至多 CAPACITY 条，余下的必由复位后的发送者唤醒。
        // SAFETY: 接收端持有事件，且只有 UI 线程消费这个唤醒。
        unsafe { ResetEvent(HANDLE(self.event().as_raw_handle()))? };
        // 按原始消息计数，持续覆盖同一快照也必须让出。原位替换保留 Activity 首次到达顺序。
        'input: for message in self.queue.try_iter().take(CAPACITY) {
            if let Message::Input(Input::Command(next)) = &message {
                for queued in batch.iter_mut().rev() {
                    let Message::Input(Input::Command(old)) = queued else {
                        break;
                    };
                    match (&*old, next) {
                        (HostCommand::Upsert(a), HostCommand::Upsert(b)) if a.id != b.id => {
                            continue;
                        }
                        (HostCommand::Upsert(_), HostCommand::Upsert(_)) => {}
                        // 不同 Alert 可能相互抢占；只合并相邻且不改变渠道和计时的同一 Alert。
                        (HostCommand::Alert(a), HostCommand::Alert(b))
                            if a.id == b.id
                                && a.channel == b.channel
                                && a.duration == b.duration
                                && a.ttl == b.ttl => {}
                        // 撤回、重载等控制消息两侧的快照必须分别交给 Stage。
                        _ => break,
                    }
                    *queued = message;
                    continue 'input;
                }
            }
            batch.push(message);
        }
        Ok(())
    }

    pub fn publish_conflict(&self, key: Arc<str>, conflict: HotkeyStatus) {
        let mut status = self
            .wake
            .hotkey
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .as_ref()
            .clone();
        status.insert(key, conflict);
        self.publish_hotkey(status);
    }

    pub fn publish_hotkey(&self, status: Statuses) {
        let mut state = self.wake.hotkey.lock().unwrap_or_else(|e| e.into_inner());
        if *state.status != status {
            state.status = Arc::new(status);
            let notify = state.notify.as_ref().and_then(Weak::upgrade);
            // 回调可重新读取 hotkey_status；窗口关闭后弱引用自然失效。
            drop(state);
            if let Some(notify) = notify {
                notify();
            }
        }
    }

    pub fn capture_hotkey(&self, id: u64, binding: Hotkey) {
        let mut state = self.wake.hotkey.lock().unwrap_or_else(|e| e.into_inner());
        state.captured = Some((id, binding));
        let notify = state.notify.as_ref().and_then(Weak::upgrade);
        drop(state);
        if let Some(notify) = notify {
            notify();
        }
    }

    pub fn notify_displays(&self) {
        let notify = {
            let mut state = self.wake.displays.lock().unwrap_or_else(|e| e.into_inner());
            state.generation = state.generation.wrapping_add(1).max(1);
            state.notify.as_ref().and_then(Weak::upgrade)
        };
        if let Some(notify) = notify {
            notify();
        }
    }

    pub fn quitting(&self) -> bool {
        self.wake.quitting.load(Ordering::Acquire)
    }

    pub fn event(&self) -> &OwnedHandle {
        &self.wake.event
    }
}

pub(crate) fn channel(
    monitor_point: &Arc<Mutex<(i32, i32)>>,
) -> Result<(InputSender, InputReceiver), Error> {
    // SAFETY: CreateEvent returns a fresh owned auto-reset event, closed once by OwnedHandle.
    let event = unsafe {
        OwnedHandle::from_raw_handle(CreateEventW(None, false, false, PCWSTR::null())?.0)
    };
    let wake = Arc::new(Wake {
        event,
        ui: thread::current().id(),
        quitting: AtomicBool::new(false),
        hotkey: Mutex::default(),
        displays: Mutex::new(DisplayState {
            generation: 1,
            notify: None,
        }),
        monitor_point: monitor_point.clone(),
    });
    let (queue, rx) = mpsc::sync_channel(CAPACITY);
    Ok((
        InputSender {
            queue,
            wake: wake.clone(),
            hotkey_input: 0,
        },
        InputReceiver { queue: rx, wake },
    ))
}
