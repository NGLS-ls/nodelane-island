//! 宿主只在开窗期间持有一个子进程和一个 Backend；UI 入口永远不读写管道。
mod wire;

use crate::{Error, named_objects::Event, notification_icon};
use island_core::prefs::{
    store::Action,
    window::{Command, Snapshot, Target},
};
use std::{
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, BorrowedHandle},
    },
    path::Path,
    process::{Child, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::*,
        UI::Shell::PathIsNetworkPathW,
        UI::WindowsAndMessaging::{
            AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId, MB_ICONWARNING,
            MessageBoxW,
        },
    },
    core::{HSTRING, Owned, PCWSTR, PWSTR},
};

pub use crate::{
    keyboard::Recording,
    native::{Apartment, Display, FONTS, init_desktop, reduced_motion},
    render::{PreviewRenderer, unpremultiply},
};
pub use wire::Inbox;

pub trait Backend: Send {
    fn snapshot(&mut self) -> Snapshot;
    fn command(&mut self, command: Command) -> Result<(), String>;
    fn handles(&self) -> Vec<BorrowedHandle<'_>>;
    fn welcome_activated(&self) {}
    fn ui(&self) -> Option<&crate::InputSender> {
        None
    }
}

type Factory = dyn Fn() -> Box<dyn Backend> + Send + Sync;
type Bounds = ((f32, f32), (f32, f32));

pub enum Down {
    Start(String, Target, Option<(i32, i32)>, Option<Bounds>),
    Data(Box<(u64, Snapshot)>),
    Activate(u64, Target),
    Stop,
    Bye,
}

pub enum Up {
    Batch(u64, Vec<Command>),
    Activated(u64),
    Closed(Option<Bounds>),
}

#[derive(Default)]
struct State {
    stopped: bool,
    worker: Option<JoinHandle<()>>,
    wake: Option<Arc<Event>>,
    child: Option<Child>,
    serial: u64,
    request: Option<Target>,
    bounds: Option<Bounds>,
}

impl State {
    fn activate(&mut self, target: Target) {
        // 普通唤起不能覆盖尚未确认的直达目标，也不能换号让原回执失效。
        if self.request.is_none() || target != Target::Home {
            self.request = Some(target);
            self.serial += 1;
        }
    }
}

#[derive(Default)]
struct Shared(Mutex<State>);

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().expect("preferences lifecycle")
    }
}

pub struct Preferences {
    factory: Arc<Factory>,
    shared: Arc<Shared>,
}

impl Preferences {
    pub fn new(factory: impl Fn() -> Box<dyn Backend> + Send + Sync + 'static) -> Self {
        Self {
            factory: Arc::new(factory),
            shared: Arc::default(),
        }
    }

    pub fn open(&self, target: Target) -> Result<(), Error> {
        let mut state = self.shared.lock();
        if state.stopped {
            return Err(Error::Check("偏好窗口正在关闭"));
        }
        if state.wake.is_some() {
            state.activate(target);
            return state.wake.as_ref().expect("active worker").signal();
        }
        let welcome = target == Target::Welcome;
        let wake = Arc::new(Event::auto_reset(None)?);
        let shared = self.shared.clone();
        let factory = self.factory.clone();
        let event = wake.clone();
        state.worker = Some(
            thread::Builder::new()
                .name("Island preferences".into())
                .spawn(move || {
                    let mut target = if welcome { Target::Home } else { target };
                    loop {
                        if let Err(error) = serve(&shared, &event, &*factory, target) {
                            tracing::error!(%error, "偏好进程已停止");
                        }
                        // 关窗途中的直达交给下一代。首启未确认则保留标记，下次正常启动再试。
                        let mut state = shared.lock();
                        if !state.stopped
                            && let Some(next) = state.request.take()
                            && next != Target::Welcome
                        {
                            target = next;
                            continue;
                        }
                        state.wake = None;
                        state.worker = None;
                        break;
                    }
                })?,
        );
        // Start 没有回执。首启也走同一个 Activate 槽，直到 GPUI 确认。
        if welcome {
            state.activate(Target::Welcome);
        }
        state.wake = Some(wake);
        Ok(())
    }

    pub fn refresh(&self) {
        if let Some(wake) = &self.shared.lock().wake {
            let _ = wake.signal();
        }
    }

    pub fn shutdown(&self) -> Result<(), Error> {
        let worker = {
            let mut state = self.shared.lock();
            state.stopped = true;
            if let Some(wake) = &state.wake {
                wake.signal()?;
            }
            state.worker.take()
        };
        if let Some(worker) = worker {
            // 仅退出时给有效编辑留出排空时间。若系统对话框或图形驱动卡住，仅结束无 VM 的偏好进程。
            let wait = |ms| {
                // SAFETY: JoinHandle 在等待期间持有线程句柄；此时没有持有生命周期锁。
                unsafe { WaitForSingleObject(HANDLE(worker.as_raw_handle()), ms) }
            };
            match wait(5000) {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT => {
                    if let Some(child) = &mut self.shared.lock().child {
                        child.kill()?;
                    }
                    // 断管后只给服务线程一次清理机会；不可在阻塞的后端上无限 join。
                    if wait(1000) != WAIT_OBJECT_0 {
                        return Err(Error::Check("偏好服务未能按时退出"));
                    }
                }
                _ => return Err(windows::core::Error::from_thread().into()),
            }
            worker
                .join()
                .map_err(|_| Error::Check("偏好服务异常退出"))?;
        }
        Ok(())
    }
}

impl Drop for Preferences {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn serve(
    shared: &Shared,
    wake: &Arc<Event>,
    factory: &Factory,
    target: Target,
) -> Result<(), Error> {
    let _apartment = Apartment::init()?;
    let mut backend = factory();
    let input = backend.ui().map_or(0, |ui| ui.hotkey_input);
    let path = std::env::current_exe()?.with_file_name("island-preferences.exe");
    let mut child = std::process::Command::new(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let mut pipe = child.stdin.take().expect("piped stdin");
    let mut replies = child.stdout.take().expect("piped stdout");
    let process = HANDLE(child.as_raw_handle());
    {
        let mut state = shared.lock();
        if state.stopped {
            child.kill()?;
            return Ok(());
        }
        state.child = Some(child);
    }
    let result = (|| {
        // 独立读端使大图下发与最后一批编辑同时到达时不会互等。容量一限制读端预取。
        let (send, receive) = mpsc::sync_channel(1);
        let ready = wake.clone();
        thread::Builder::new()
            .name("Island preferences input".into())
            .spawn(move || {
                loop {
                    let message = Up::read(&mut replies);
                    let end = matches!(message, Err(_) | Ok(Up::Closed(_)));
                    if send.send(message).is_err() || ready.signal().is_err() || end {
                        break;
                    }
                }
            })?;
        let mut out = wire::Output::default();
        let start = Down::Start(
            env!("CARGO_PKG_VERSION").into(),
            target,
            backend.ui().map(crate::InputSender::monitor_point),
            shared.lock().bounds,
        );
        // SAFETY: 只给本次创建、持有进程句柄的子进程前台权。
        unsafe {
            let _ = AllowSetForegroundWindow(pid);
        }
        out.down(&mut pipe, &start)?;
        let mut activated = 0;
        let mut welcome = None;
        let mut stopping = false;
        let mut through = 0;
        let mut failure = None;
        let mut store_failure = None;
        loop {
            while let Ok(message) = receive.try_recv() {
                match message? {
                    Up::Activated(id) => {
                        if welcome == Some(id) {
                            welcome = None;
                            backend.welcome_activated();
                        }
                        let mut state = shared.lock();
                        if state.serial == id {
                            state.request = None;
                        }
                    }
                    Up::Closed(bounds) => {
                        shared.lock().bounds = bounds;
                        return out.down(&mut pipe, &Down::Bye).map_err(Error::from);
                    }
                    Up::Batch(serial, commands) => {
                        if serial <= through || commands.is_empty() || commands.len() > 64 {
                            return Err(Error::Check("无效的偏好命令批次"));
                        }
                        through = serial;
                        if commands.iter().any(|c| {
                            !matches!(
                                c,
                                Command::VisibleChannels(_)
                                    | Command::Store(Action::Visible(_) | Action::Screenshot(_))
                            )
                        }) {
                            failure = None;
                        }
                        for command in commands {
                            let store =
                                matches!(&command, Command::Store(action) if !action.quiet());
                            let result = match command {
                                Command::Accessibility => crate::open_path(
                                    "ms-settings:easeofaccess-visualeffects".as_ref(),
                                )
                                .map_err(|err| err.to_string()),
                                other => backend.command(other),
                            };
                            // 安装转交失败不能被同批无关命令覆盖，也不能误认上次安装回执。
                            if store {
                                store_failure = result.err();
                            } else if let Err(error) = result {
                                failure = Some(Arc::from(error));
                            }
                        }
                    }
                }
            }
            let (stop, serial, request) = {
                let state = shared.lock();
                (state.stopped, state.serial, state.request.clone())
            };
            if stop && !stopping {
                stopping = true;
                out.down(&mut pipe, &Down::Stop)?;
            } else if !stop
                && activated != serial
                && let Some(request) = request
            {
                activated = serial;
                if request == Target::Welcome {
                    welcome = Some(serial);
                }
                // SAFETY: 二次启动者已把前台权转交托盘，子进程仍由当前服务持有。
                unsafe {
                    let _ = AllowSetForegroundWindow(pid);
                }
                out.down(&mut pipe, &Down::Activate(serial, request))?;
            }
            let mut snapshot = backend.snapshot();
            snapshot.environment.hotkey_input = input;
            if let Some(error) = &store_failure {
                Arc::make_mut(&mut snapshot.store).error = Some(error.clone());
            }
            if failure.is_some() {
                snapshot.error.clone_from(&failure);
            }
            out.down(&mut pipe, &Down::Data(Box::new((through, snapshot))))?;
            let borrowed = backend.handles();
            let mut handles = vec![wake.handle()];
            handles.extend(borrowed.iter().map(|h| HANDLE(h.as_raw_handle())));
            // SAFETY: 等待期间后端和唤醒事件保持存活，借用句柄不可被替换。
            if unsafe { WaitForMultipleObjects(&handles, false, INFINITE) } == WAIT_FAILED {
                return Err(windows::core::Error::from_thread().into());
            }
        }
    })();
    drop(pipe);
    // 等待时 Child 留在共享槽，宿主退出仍可终止卡在 GPUI 析构中的进程。
    // SAFETY: 只有本线程取走 Child；shutdown 只调用 kill，不会关闭进程句柄。
    let exited = result.is_ok() && unsafe { WaitForSingleObject(process, 5000) } == WAIT_OBJECT_0;
    let mut child = shared.lock().child.take();
    let result = if exited {
        Ok(())
    } else if let Some(child) = &mut child
        && let Err(error) = child.kill()
    {
        Err(error.into())
    } else {
        result.and(Err(Error::Check("偏好进程未能按时退出")))
    };
    // 子进程异常退出时控件未必析构，即使终止失败也要退出录制状态。
    if input != 0 {
        crate::keyboard::finish_recording(HWND(input as _));
    }
    result
}

/// 命令行与托盘消息共用入口校验；这里只检查路径，验签由本地导入流程完成。
pub fn is_package_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let [letter, b':', b'\\' | b'/', ..] = text.as_bytes() else {
        return false;
    };
    let extension = path.extension().unwrap_or_default();
    if !letter.is_ascii_alphabetic() || !extension.eq_ignore_ascii_case("island") {
        return false;
    }
    // 逐段拒绝空段、尾点和空格、数据流及非法字符。带扩展名或上标数字的设备名也无效。
    static INVALID: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"^$|[. ]$|[:<>"|?*\p{Cc}]|"#,
            r"(?i)^(con|conin\$|conout\$|clock\$|nul|aux|prn|(com|lpt)[0-9¹²³]) *(\.|$)",
        ))
        .expect("invalid Windows file names")
    });
    let root = [u16::from(*letter), b':' as u16, b'\\' as u16, 0];
    // SAFETY: 只用以 NUL 结尾的盘符根目录检查映射网络驱动器。
    !unsafe { PathIsNetworkPathW(PCWSTR(root.as_ptr())) }.as_bool()
        && !text[3..]
            .split(['\\', '/'])
            .any(|part| INVALID.is_match(part))
}

/// 转交失败的次实例没有控制台或偏好窗口，直接在启动桌面提示。
pub fn import_error(message: &str) {
    warning("NodeLane Island · 无法导入插件包", message);
}

pub fn warning(title: &str, message: &str) {
    // SAFETY: 两个字符串在对话框关闭前有效，无所属窗口。
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(message),
            &HSTRING::from(title),
            MB_ICONWARNING,
        )
    };
}

/// 只向同一桌面上、同一可执行文件的托盘进程转交前台权和可选的插件包路径。
pub fn allow_activation(ready: &Event, import: Option<&Path>) -> Result<(), Error> {
    let exe = std::env::current_exe()?;
    // SAFETY: 就绪事件和查询缓冲区均在调用期间有效，进程句柄持有到路径转交结束。
    unsafe {
        // 普通激活可预先置位；导入要等托盘能接收路径，启动失败时也须限时退出。
        if import.is_some() && WaitForSingleObject(ready.handle(), 15_000) != WAIT_OBJECT_0 {
            return Err(Error::Check("等待托盘就绪超时"));
        }
        let hwnd = FindWindowW(notification_icon::CLASS, None)?;
        let mut pid = 0;
        let thread = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process = Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
        let mut path = vec![0; 32768];
        let mut len = path.len() as u32;
        let buffer = PWSTR(path.as_mut_ptr());
        QueryFullProcessImageNameW(*process, PROCESS_NAME_WIN32, buffer, &mut len)?;
        if pid == std::process::id()
            || exe.as_os_str() != std::ffi::OsString::from_wide(&path[..len as usize])
            || GetWindowThreadProcessId(hwnd, None) != thread
        {
            return Err(Error::Check("托盘进程不属于当前副本"));
        }
        let _ = AllowSetForegroundWindow(pid);
        if let Some(path) = import {
            notification_icon::send_import(hwnd, path)?;
        }
    }
    Ok(())
}

#[test]
fn pending_welcome_keeps_its_serial_on_home_but_yields_to_import() {
    let mut state = State::default();
    state.activate(Target::Welcome);
    let sent = state.serial;
    state.activate(Target::Home);
    assert!(state.request == Some(Target::Welcome));
    assert_eq!(state.serial, sent);
    state.activate(Target::Import("example.island".into()));
    assert!(matches!(state.request, Some(Target::Import(_))));
    assert_ne!(state.serial, sent);
}
