use super::*;
use island_core::{
    layout::{Paint, SCROLL_GUTTER},
    stage::TextEdit,
    view::{
        EDITOR_LIMIT, EditorEvent, EditorOptions, NEWLINES, Rect, TextSelection, editor_char_units,
        editor_units,
    },
};
use windows::{
    Win32::{
        Graphics::Gdi::{
            ANTIALIASED_QUALITY, CreateFontIndirectW, DEFAULT_CHARSET, HFONT, InvalidateRect,
            LOGFONTW,
        },
        UI::{
            Controls::{
                EM_GETSEL, EM_LIMITTEXT, EM_LINEFROMCHAR, EM_LINESCROLL, EM_REPLACESEL,
                EM_SCROLLCARET, EM_SETEXTENDEDSTYLE, EM_SETMARGINS, EM_SETREADONLY, EM_SETSEL,
                ES_EX_ALLOWEOL_CR, ES_EX_ALLOWEOL_LF, ES_EX_CONVERT_EOL_ON_PASTE,
            },
            Input::Ime::{GCS_COMPSTR, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext},
        },
    },
    core::{HSTRING, Owned, Result as WinResult},
};

// 子窗口先于字体和父窗口释放。编辑期间由 EDIT 独占光标、选区、撤销栈和输入法。
pub(super) struct Editor {
    window: Window,
    font: Option<Owned<HFONT>>,
    bounds: RECT,
    alpha: u8,
    scale: f32,
    wheel: i32,
    // ES_MULTILINE 只能在创建时指定；切换模式留到下次激活，不能销毁当前撤销栈。
    multiline: bool,
    submit_on_enter: bool,
    pending_selection: Option<TextSelection>,
    pending_high: Option<WPARAM>,
    options: Arc<EditorOptions>,
    original: (Arc<str>, TextSelection),
    range: (usize, usize),
    edit: TextEdit,
}

// Lua 以字符定位；EDIT 以 UTF-16 定位，换行额外占一个 CR。越界光标落在文末。
fn native_range(text: &str, selection: TextSelection) -> (usize, usize) {
    let mut chars = text.chars().map(editor_char_units);
    let mut take = |n| chars.by_ref().take(n).sum::<usize>();
    let start = take(selection.start);
    (start, start + take(selection.length))
}

fn selection(text: &str, (start, end): (usize, usize)) -> TextSelection {
    let mut result = TextSelection::default();
    let mut units = 0;
    for c in text.chars() {
        units += editor_char_units(c);
        if units > end {
            break;
        }
        if units <= start {
            result.start += 1;
        } else {
            result.length += 1;
        }
    }
    result
}

impl Editor {
    pub(super) fn hwnd(&self) -> HWND {
        self.window.0
    }

    fn new(parent: HWND, edit: TextEdit, options: Arc<EditorOptions>) -> WinResult<Self> {
        let text = HSTRING::from(edit.text.replace('\n', "\r\n"));
        let style = if options.style.multiline {
            ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN
        } else {
            ES_AUTOHSCROLL
        };
        // 输入窗没有 GDI 重定向表面，普通 EDIT 不可见。独立分层的子窗口仍受父窗口区域裁剪。
        // SAFETY: 父窗口与控件在同一 UI 线程，系统类复制初值；失败路径由 Window 回收。
        let window = Window(unsafe {
            CreateWindowExW(
                WS_EX_LAYERED,
                w!("EDIT"),
                &text,
                WS_CHILD | WINDOW_STYLE(style as u32),
                0,
                0,
                0,
                0,
                Some(parent),
                None,
                None,
                None,
            )?
        });
        if options.style.multiline {
            // 让系统在粘贴时统一 CR/LF，正常粘贴和撤销仍由同一次原生操作完成。
            let flags = ES_EX_ALLOWEOL_CR | ES_EX_ALLOWEOL_LF | ES_EX_CONVERT_EOL_ON_PASTE;
            // SAFETY: 只设置刚创建的 EDIT 的换行样式，掩码和值均为整数。
            unsafe {
                SendMessageW(
                    window.0,
                    EM_SETEXTENDEDSTYLE,
                    Some(WPARAM(flags as usize)),
                    Some(LPARAM(flags as isize)),
                );
            }
        }
        Ok(Self {
            window,
            font: None,
            bounds: RECT::default(),
            alpha: 0,
            scale: 0.,
            wheel: 0,
            multiline: options.style.multiline,
            submit_on_enter: options.submit_on_enter,
            pending_selection: None,
            pending_high: None,
            original: (edit.text.clone(), edit.selection),
            range: (0, 0),
            options,
            edit,
        })
    }

    fn configure(&mut self, parent: HWND, next: &Arc<EditorOptions>) {
        let first = self.font.is_none();
        if !first && Arc::ptr_eq(&self.options, next) && self.pending_selection.is_none() {
            return;
        }
        // 不提前套用另一种模式的回车策略，否则多行草稿可能意外提交。
        if next.style.multiline == self.multiline {
            self.submit_on_enter = next.submit_on_enter;
        }
        let h = self.hwnd();
        if first || self.options.color != next.color || self.options.readonly != next.readonly {
            let c = next.color;
            let channel = |v: u8| (u32::from(v) * u32::from(c.a) + 127) / 255;
            let rgb = channel(c.r) | channel(c.g) << 8 | channel(c.b) << 16;
            // SAFETY: 本线程输入窗只有一个 EDIT 子窗口，用户数据只保存颜色整数。
            unsafe {
                SetWindowLongPtrW(parent, GWLP_USERDATA, rgb as isize);
                SendMessageW(
                    h,
                    EM_SETREADONLY,
                    Some(WPARAM(next.readonly as usize)),
                    None,
                );
                let _ = InvalidateRect(Some(h), None, true);
            }
        }
        if next.style != self.options.style {
            self.scale = 0.;
        }
        if first || next.max_length != self.options.max_length {
            // SAFETY: 修改上限不截断已有草稿，仍可删除字符。
            unsafe { SendMessageW(h, EM_LIMITTEXT, Some(WPARAM(next.max_length)), None) };
        }
        // 同一选区参数不能在每次 on_change 刷新时把用户光标拉回去。
        if !first && next.selection != self.options.selection {
            self.pending_selection = next.selection;
        }
        self.options = next.clone();
        // 输入法组词只推迟定位，不阻塞只读、长度限制或事件订阅的更新。
        if let Some(sel) = self.pending_selection
            && !self.composing()
            && let Some((text, _)) = self.read()
        {
            self.pending_selection = None;
            self.select(native_range(&text, sel));
            // SAFETY: EM_SETSEL 不发送 EN_CHANGE，沿用输入采样消息通知插件，失效窗口由父窗过滤。
            unsafe {
                let _ = PostMessageW(
                    Some(parent),
                    EDITOR_CHANGED,
                    WPARAM(h.0 as usize),
                    LPARAM(0),
                );
            }
        }
    }

    fn place(&mut self, rect: Rect, opacity: f32, projection: Projection) -> WinResult<()> {
        let scale = projection.scale;
        let x = |v: f32| projection.x + (v * scale).round() as i32;
        let y = |v: f32| projection.y + (v * scale).round() as i32;
        let r = RECT {
            left: x(rect.x),
            top: y(rect.y),
            right: x(rect.right()),
            bottom: y(rect.bottom()),
        };
        let h = self.hwnd();
        // 当前帧的透明度包含迁移遮挡。只改变子窗合成，不隐藏窗口或释放焦点。
        let alpha = (opacity * 255.).round() as u8;
        if self.font.is_none() || self.alpha != alpha {
            // SAFETY: 本线程持有分层子窗口，LWA_ALPHA 只使用常量透明度。
            unsafe { SetLayeredWindowAttributes(h, COLORREF(0), alpha, LWA_ALPHA)? };
            self.alpha = alpha;
        }
        if r != self.bounds {
            // SAFETY: 坐标相对父输入窗客户区，只跟随正文，不改变焦点和层级。
            unsafe {
                SetWindowPos(
                    h,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )?;
            }
            self.bounds = r;
        }
        if self.scale != scale {
            let style = &self.options.style;
            let mut spec = LOGFONTW {
                lfHeight: -(style.size * scale).round() as i32,
                lfWeight: style.role.metrics().weight.into(),
                lfCharSet: DEFAULT_CHARSET,
                lfQuality: ANTIALIASED_QUALITY,
                ..Default::default()
            };
            // GDI 不使用 DirectWrite 的中文回退表，显式指定相同字族，避免中文变成宋体。
            for (dst, unit) in spec.lfFaceName.iter_mut().zip(
                style
                    .font
                    .as_deref()
                    .unwrap_or("Microsoft YaHei UI")
                    .encode_utf16(),
            ) {
                *dst = unit;
            }
            // SAFETY: CreateFontIndirectW 复制参数，替换成功后才释放旧字体。
            unsafe {
                let font = Owned::new(CreateFontIndirectW(&spec));
                if font.is_invalid() {
                    return Err(E_OUTOFMEMORY.into());
                }
                SendMessageW(
                    h,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
                SendMessageW(
                    h,
                    EM_SETMARGINS,
                    Some(WPARAM((EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize)),
                    None,
                );
                self.font = Some(font);
            }
            self.scale = scale;
        }
        Ok(())
    }

    fn select(&self, (start, end): (usize, usize)) {
        // SAFETY: 选区仅传入本线程控件的 UTF-16 偏移，不传指针。
        unsafe {
            SendMessageW(
                self.hwnd(),
                EM_SETSEL,
                Some(WPARAM(start)),
                Some(LPARAM(end as isize)),
            );
            SendMessageW(self.hwnd(), EM_SCROLLCARET, None, None);
        }
    }

    fn current_range(&self) -> (usize, usize) {
        // SAFETY: 编辑上限小于 65535，可直接读取返回值中的两个无符号字，无需指针。
        let packed = unsafe { SendMessageW(self.hwnd(), EM_GETSEL, None, None) }.0 as usize;
        (packed & 0xffff, (packed >> 16) & 0xffff)
    }

    fn activate(&mut self, range: (usize, usize), row: Option<isize>) -> WinResult<()> {
        let h = self.hwnd();
        self.window.visible(true);
        // SAFETY: 先取得父窗口的前台授权再在本线程移焦。选区消息只传入正文的 UTF-16 坐标。
        unsafe {
            let _ = SetFocus(Some(h));
            if GetFocus() != h {
                return Err(E_ACCESSDENIED.into());
            }
            if let Some(row) = row {
                // 两套排版的换行位置可以不同，尽量把命中的字保留在原来的可见行。
                let line = SendMessageW(h, EM_LINEFROMCHAR, Some(WPARAM(range.0)), None).0;
                SendMessageW(h, EM_LINESCROLL, None, Some(LPARAM(line - row)));
            }
        }
        self.select(range);
        self.range = self.current_range();
        self.edit.selection = selection(&self.edit.text, self.range);
        self.original.1 = self.edit.selection;
        Ok(())
    }

    fn composing(&self) -> bool {
        // SAFETY: 只查询组词长度，每个有效上下文均在原线程配对释放。
        unsafe {
            let context = ImmGetContext(self.hwnd());
            if context.is_invalid() {
                return false;
            }
            let composing = ImmGetCompositionStringW(context, GCS_COMPSTR, None, 0) > 0;
            let _ = ImmReleaseContext(self.hwnd(), context);
            composing
        }
    }

    fn read(&self) -> Option<(String, (usize, usize))> {
        // SAFETY: 同步读取本线程控件。不能用读取失败的空串覆盖插件原值。
        let buf = unsafe {
            SetLastError(ERROR_SUCCESS);
            let len = GetWindowTextLengthW(self.hwnd()) as usize;
            if len > EDITOR_LIMIT || len == 0 && GetLastError().is_err() {
                return None;
            }
            let mut buf = vec![0; len + 1];
            if GetWindowTextW(self.hwnd(), &mut buf) as usize != len {
                return None;
            }
            buf.truncate(len);
            buf
        };
        let (start, end) = self.current_range();
        let mut range = (0, 0);
        let len = buf.len();
        let mut text = String::with_capacity(len);
        let mut chars = char::decode_utf16(buf).peekable();
        let (mut raw, mut native) = (0, 0);
        let mut repair = false;
        while let Some(item) = chars.next() {
            raw += 1;
            let c = match item {
                Ok('\r') if self.multiline && chars.next_if_eq(&Ok('\n')).is_some() => {
                    raw += 1;
                    '\n'
                }
                Ok(c) if NEWLINES.contains(&c) => {
                    // 非标准粘贴可能只占一个单元。放不下完整 CRLF 时保留词间空格，不挤掉原文。
                    repair = true;
                    if self.multiline && native + 2 + (len - raw) <= self.options.max_length {
                        '\n'
                    } else {
                        ' '
                    }
                }
                Ok(c) => {
                    raw += c.len_utf16() - 1;
                    c
                }
                // 粘贴截断后还可能继续删除或移动光标，不能靠当前长度判断代理对是否完整。
                Err(_) => {
                    repair = true;
                    continue;
                }
            };
            text.push(c);
            native += editor_char_units(c);
            if raw <= start {
                range.0 = native;
            }
            if raw <= end {
                range.1 = native;
            }
        }
        if repair {
            let h = self.hwnd();
            let corrected = HSTRING::from(text.replace('\n', "\r\n"));
            // EDIT 只有一级撤销。先退回粘贴前，再把修正后的正文作为一次可撤销操作写入。
            // SAFETY: 本线程控件同步复制字符串，中间的 EN_CHANGE 只会异步采样最终值。
            unsafe {
                if native <= self.options.max_length && SendMessageW(h, WM_UNDO, None, None).0 != 0
                {
                    SendMessageW(h, EM_SETSEL, None, Some(LPARAM(-1)));
                    SendMessageW(
                        h,
                        EM_REPLACESEL,
                        Some(WPARAM(1)),
                        Some(LPARAM(corrected.as_ptr() as isize)),
                    );
                } else {
                    // 没有撤销记录或上限已调低时，避免替换选区截断已有草稿。
                    let _ = SetWindowTextW(h, &corrected);
                }
            }
            self.select(range);
        }
        Some((text, range))
    }

    fn notify(&self, stage: &mut Stage<TextLayouts>, kind: EditorEvent) {
        if self.options.listens(kind) {
            stage.editor_event(TextEdit {
                kind,
                ..self.edit.clone()
            });
        }
    }

    fn sample(&mut self, stage: &mut Stage<TextLayouts>) -> bool {
        let Some((text, range)) = self.read() else {
            return false;
        };
        let changed = text != self.edit.text.as_ref();
        if changed || self.range != range {
            let previous = self.edit.selection;
            self.range = range;
            self.edit.selection = selection(&text, range);
            if changed {
                self.edit.text = text.into();
                self.notify(stage, EditorEvent::Change);
            }
            if self.edit.selection != previous {
                self.notify(stage, EditorEvent::SelectionChange);
            }
        }
        true
    }

    pub(super) fn changed(&mut self, stage: &mut Stage<TextLayouts>) {
        // 即使只订阅提交，也要在粘贴后及时修复控件中的异常换行和截断字符。
        if !self.composing() {
            self.sample(stage);
        }
    }

    fn finish(mut self, stage: &mut Stage<TextLayouts>) {
        // 结束键可能先于异步 EN_CHANGE 出队，提交前补取最后一版。取消只回传入场时的值。
        if self.edit.kind == EditorEvent::Cancel {
            (self.edit.text, self.edit.selection) = self.original.clone();
            self.notify(stage, EditorEvent::Cancel);
        } else if self.sample(stage) {
            if self.edit.text != self.original.0 {
                self.notify(stage, EditorEvent::Commit);
            }
            if self.edit.kind == EditorEvent::Submit {
                self.notify(stage, EditorEvent::Submit);
            }
        }
        self.notify(stage, EditorEvent::Blur);
    }
}

impl App {
    pub(super) fn sync_editor(&mut self, now: Duration) {
        if self.stage.editing() {
            if let Err(error) = self.place_editor() {
                tracing::warn!(%error, "无法在展开体内编辑");
                self.stage.handle(Input::CancelInteraction, now);
            } else {
                return;
            }
        }
        if let Some(editor) = self.editor.take() {
            editor.finish(&mut self.stage);
        }
    }

    fn place_editor(&mut self) -> WinResult<()> {
        let (cmd, point) = self.stage.editor_view().ok_or(E_UNEXPECTED)?;
        let mut projection = self.desktop.as_ref().map_or_else(
            || Projection::input(self.display),
            |d| d.project(cmd.rect.center().0, true),
        );
        // 输入窗收紧到可交互区域后，它的客户区原点不再等于工作区原点。
        // 子编辑框位置仍按窗口客户区计算，因此扣除输入窗左上角的偏移。
        let base = self.desktop.as_ref().map_or(self.display.work, |d| d.input);
        let window = self.input_window.rect()?;
        projection.x += base.left - window.left;
        projection.y += base.top - window.top;
        let (Owner::Activity(id), Paint::ScrollText(run)) = (cmd.owner, cmd.paint) else {
            return Err(E_UNEXPECTED.into());
        };
        let (text, options) = run.editor.as_ref().ok_or(E_UNEXPECTED)?;
        if let Some(editor) = &mut self.editor {
            editor.configure(self.input_window.0, options);
            return editor.place(cmd.rect, cmd.opacity, projection);
        }
        let (range, row) = if let Some(sel) = options.selection {
            (native_range(text, sel), None)
        } else if let Some(p) = point.filter(|_| !text.is_empty()) {
            // 按当前帧文字的中心和缩放反算排版坐标，保留未停稳的滚动偏移。
            let (cx, cy) = cmd.rect.center();
            let x = (p.x - cx) / cmd.scale + (cmd.layout_size.width + SCROLL_GUTTER) * 0.5;
            let y = (p.y - cy) / cmd.scale + cmd.layout_size.height * 0.5;
            let at = self.layouts.editor_caret(run, x, y + cmd.scroll_y)?;
            (
                (at, at),
                run.style
                    .multiline
                    .then_some((y / run.style.line_height()) as isize),
            )
        } else {
            let end = editor_units(text);
            ((end, end), None)
        };
        let mut editor = Editor::new(
            self.input_window.0,
            TextEdit {
                id: id.clone(),
                node: cmd.node.clone(),
                path: cmd.path.clone(),
                text: text.clone(),
                selection: TextSelection::default(),
                kind: EditorEvent::Blur,
            },
            options.clone(),
        )?;
        editor.configure(self.input_window.0, options);
        editor.place(cmd.rect, cmd.opacity, projection)?;
        // 键盘导航已有归还目标，不能用输入窗自身覆盖它。
        if self.keyboard_focus.is_none() {
            self.keyboard_focus =
                Some(KeyboardFocus::enter(self.input_window.0)?.ok_or(E_ACCESSDENIED)?);
        }
        editor.activate(range, row)?;
        editor.notify(&mut self.stage, EditorEvent::Focus);
        self.editor = Some(editor);
        Ok(())
    }

    pub(super) fn editor_message(&mut self, msg: &MSG, now: Duration) -> Result<(), Error> {
        let editor = self.editor.as_mut().expect("消息目标是当前编辑框");
        if msg.message == WM_CHAR {
            // WM_CHAR 分条投递代理对，收齐才交给 EDIT，防止异步采样把高代理误当成粘贴残片。
            let unit = msg.wParam.0;
            let high = editor.pending_high.take();
            if (0xd800..=0xdbff).contains(&unit) {
                editor.pending_high = Some(msg.wParam);
                return Ok(());
            }
            let low = (0xdc00..=0xdfff).contains(&unit);
            if low || editor.multiline && unit == '\r' as usize {
                let (start, end) = editor.current_range();
                // SAFETY: 查询已确认属于本线程的 EDIT，选区与窗口长度同为 UTF-16 单元。
                let len = unsafe { GetWindowTextLengthW(msg.hwnd) } as usize;
                // 只余一个单元时截断多行回车的 CRLF 可能使 USER32 崩溃。
                if len.saturating_sub(end - start) + 2 > editor.options.max_length {
                    return Ok(());
                }
                if low {
                    let Some(high) = high else { return Ok(()) };
                    // SAFETY: 两个字符消息交给同一线程的控件，中间不处理采样通知。
                    unsafe { SendMessageW(msg.hwnd, WM_CHAR, Some(high), Some(msg.lParam)) };
                }
            }
        }
        if msg.message == WM_MOUSEWHEEL {
            if !editor.multiline {
                return Ok(());
            }
            let point = POINT {
                x: msg.lParam.0 as i16 as i32,
                y: (msg.lParam.0 >> 16) as i16 as i32,
            };
            // SAFETY: 滚轮可能按焦点投递，只滚动指针实际命中的正文。
            if unsafe { WindowFromPoint(point) } != msg.hwnd {
                return Ok(());
            }
            // 无系统滚动条的 EDIT 不响应滚轮；每格三行，保留高精度设备不足一行的增量。
            editor.wheel -= 3 * (msg.wParam.0 >> 16) as i16 as i32;
            let lines = editor.wheel / WHEEL_DELTA as i32;
            editor.wheel %= WHEEL_DELTA as i32;
            if lines != 0 {
                // SAFETY: 目标是本线程的多行编辑框，参数仅为有符号行数。
                unsafe {
                    SendMessageW(msg.hwnd, EM_LINESCROLL, None, Some(LPARAM(lines as isize)))
                };
            }
            return Ok(());
        }
        if matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN) {
            let key = VIRTUAL_KEY(msg.wParam.0 as u16);
            // 单行 EDIT 的 Alt+Backspace 会绕过 ES_READONLY；恢复可写后仍允许撤销。
            if editor.options.readonly && msg.message == WM_SYSKEYDOWN && key == VK_BACK {
                return Ok(());
            }
            // SAFETY: 获取本次出队按键的修饰键状态；AltGr 也会置位 Ctrl，须留给键盘布局。
            let down = |k: VIRTUAL_KEY| unsafe { GetKeyState(i32::from(k.0)) < 0 };
            let ctrl = down(VK_CONTROL) && !down(VK_MENU);
            let close = key == VK_F4 && msg.message == WM_SYSKEYDOWN;
            let submit = key == VK_RETURN
                && !down(VK_MENU)
                && (ctrl || !editor.multiline || editor.submit_on_enter && !down(VK_SHIFT));
            if close || (key == VK_ESCAPE || submit || key == VK_TAB) && !editor.composing() {
                if key == VK_ESCAPE && editor.options.listens(EditorEvent::Cancel) {
                    editor.edit.kind = EditorEvent::Cancel;
                } else if submit {
                    editor.edit.kind = EditorEvent::Submit;
                }
                self.stage.handle(Input::EndNavigation, now);
                return self.sync_hook(now);
            }
            if ctrl && key == VK_A && !down(VK_SHIFT) && !editor.composing() {
                // SAFETY: 当前 EDIT 的全选消息不含指针。
                unsafe { SendMessageW(msg.hwnd, EM_SETSEL, None, Some(LPARAM(-1))) };
                editor.changed(&mut self.stage);
                return Ok(());
            }
        }
        // 只有正在编辑的子窗口翻译字符消息，导航键不进入输入法。
        // SAFETY: MSG 来自本线程消息队列，目标控件在本次分发期间存活。
        unsafe {
            let _ = TranslateMessage(msg);
            DispatchMessageW(msg);
        }
        // 标准 EDIT 没有选区通知。仅在订阅后按输入消息比较光标，不启动轮询时钟。
        if msg.message == WM_IME_ENDCOMPOSITION
            || editor.options.listens(EditorEvent::SelectionChange)
                && editor.range != editor.current_range()
        {
            editor.changed(&mut self.stage);
        }
        Ok(())
    }
}
