use super::*;

/// 先等本帧完成页面跳转和 Dock 排版，再复制一次画面。收起时画面可独立于 HWND 存在。
pub enum PrefsMotion {
    Pending(Option<Box<fx::PrefsFlight>>),
    Opening(Box<fx::PrefsFlight>),
    Leaving(Box<fx::PrefsFlight>),
}

impl App {
    pub fn prefs_command(&mut self, h: isize, cmd: u32) {
        if !self.is_prefs(h) { return; }
        let min = self.prefs.as_ref().is_some_and(|p| p.min);
        match cmd {
            SC_CLOSE => { self.dismiss_prefs(true); }
            SC_MINIMIZE if !min => { self.dismiss_prefs(false); }
            SC_RESTORE if min => self.open_prefs(),
            _ => {}
        }
    }

    fn prefs_genie(&self, enabled: bool) -> bool {
        #[cfg(feature = "shot")]
        if !crate::shot::SHOW.load(std::sync::atomic::Ordering::Relaxed) { return false; }
        enabled && self.genie_ok() && self.prefs.as_ref().is_some_and(|p| p.surf.direct())
    }

    pub(super) fn enter_prefs(&mut self, fresh: bool) {
        let animate = self.prefs_genie(if fresh { self.cfg.genie_open } else { self.cfg.genie_min });
        self.prefs_motion = match self.prefs_motion.take() {
            Some(PrefsMotion::Leaving(mut f)) if animate && !fresh => {
                f.reverse();
                Some(PrefsMotion::Opening(f))
            }
            // 关闭后立即重开：新窗口的页签、尺寸可能不同。用新画面继承旧进度。
            Some(PrefsMotion::Leaving(f)) if animate => Some(PrefsMotion::Pending(Some(f))),
            _ if animate => Some(PrefsMotion::Pending(None)),
            _ => None,
        };
        if let Some(p) = &mut self.prefs {
            p.min = false;
            if self.prefs_motion.is_some() { p.fade.snap(); }
            else { p.fade.enter(!p.surf.shown.get()); }
            unsafe {
                if IsIconic(p.surf.hwnd).as_bool() { let _ = ShowWindow(p.surf.hwnd, SW_RESTORE); }
            }
        }
    }

    fn prefs_flight(&self, opening: bool, from: Option<&fx::PrefsFlight>) -> Option<Box<fx::PrefsFlight>> {
        let p = self.prefs.as_ref()?;
        let spot = self.prefs_spot()?;
        fx::PrefsFlight::new(&p.surf, spot, opening).and_then(|f| f.start(from))
            .inspect_err(|e| log(&format!("设置窗口动画回退: {e}"))).ok()
    }

    /// 标题栏、Dock、切换器和系统命令共用。只在主位、设置未与 pop 交换时执行。
    pub fn dismiss_prefs(&mut self, close: bool) -> bool {
        if self.away() { return self.home(|a| a.dismiss_prefs(close)); }
        let Some(p) = &self.prefs else { return true };
        if p.min && !close { return true; }
        let visible = !p.min && p.surf.shown.get();
        if !self.finish_prefs() { return false; }
        self.pop_fx();
        crate::store::clear_ask(None);
        let animate = visible && self.prefs_genie(if close { self.cfg.genie_close } else { self.cfg.genie_min });
        let interrupted = self.prefs_motion.is_some();
        let flight = match self.prefs_motion.take() {
            Some(PrefsMotion::Opening(mut f)) if animate => { f.reverse(); Some(f) }
            None if animate => self.prefs_flight(false, None),
            _ => None,
        };
        self.prefs_motion = flight.map(PrefsMotion::Leaving);
        let Some(p) = &mut self.prefs else { return true };
        if self.prefs_motion.is_some() || interrupted {
            p.fade.snap();
            p.min = true; // 退场网格已接管，禁止 Drop 再叠一层面板淡出。
        }
        if close {
            let h = p.surf.hwnd.0 as isize;
            self.prefs = None;
            self.mru.retain(|x| *x != h);
            if self.prefs_motion.is_none() { self.sync_dock(); }
        } else {
            if p.min || unsafe { IsIconic(p.surf.hwnd) }.as_bool() {
                p.min = true;
                p.surf.minimize_settings();
            } else { p.minimize(); }
            self.dock.dirty = true;
            self.cancel_menu_sub();
            self.sub = None;
        }
        // 退场动画结束后再清理。最小化时仍保留缩略图和还原所需的资源。
        self.timer(T_TRIM, 5000);
        true
    }

    /// 焦点切走或用户已经开始操作，立即交还真窗口，避免覆盖在新前台上。
    pub fn settle_prefs_open(&mut self) {
        if matches!(self.prefs_motion, Some(PrefsMotion::Opening(_) | PrefsMotion::Pending(_))) {
            if let Some(p) = &self.prefs { p.fade.apply(&p.surf); }
            self.prefs_motion = None;
        }
    }

    pub fn prefs_tick(&mut self) {
        let Some(mut motion) = self.prefs_motion.take() else { return };
        match &mut motion {
            PrefsMotion::Pending(from) => {
                if let Some(f) = self.prefs_flight(true, from.as_deref()) {
                    self.prefs_motion = Some(PrefsMotion::Opening(f));
                    return;
                }
            }
            PrefsMotion::Opening(f) | PrefsMotion::Leaving(f) => {
                if f.step().unwrap_or(false) {
                    self.prefs_motion = Some(motion);
                    return;
                }
            }
        }
        if let Some(p) = &mut self.prefs {
            if !p.min {
                if matches!(motion, PrefsMotion::Pending(_)) { p.fade.enter(true); }
                p.fade.apply(&p.surf);
            }
        } else {
            // 真窗口已关，图标等最后一帧到达后才撤掉。
            self.sync_dock();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用隐藏窗口模拟最小化后的清理与恢复，不向 Shell 显示测试窗口。
    #[cfg(not(feature = "shot"))]
    #[test]
    #[ignore = "需要硬件显卡和窗口站，验证设置交换链上一帧在 Trim 后仍可读"]
    fn minimized_settings_trim_preserves_last_frame_and_redraw() {
        let g = Gfx::new(RENDER_GPU).unwrap();
        assert_eq!(g.kind, RENDER_GPU);
        let mut s = Surface::swift(&g, w!("STATIC"), true, 2.).unwrap();
        assert!(s.direct());
        s.place(0, 0, 1280, 768);
        let draw = |color| assert!(s.draw_hidden(&g, 255, |g| g.fill(R::new(0., 0., 640., 384.), 0., rgba(color, 1.))));
        draw(0x124578);
        let before = s.test_pixels();
        assert_eq!(before[..4], [120, 69, 18, 255]);
        // 不额外持有任何后缓冲引用。
        for _ in 0..2 {
            s.trim_minimized_settings(&g);
            assert!(s.prefs_frame().is_some());
            assert!(s.test_pixels() == before, "清理后上一帧发生变化");
        }
        draw(0x783412);
        let after = s.test_pixels();
        assert_eq!(after[..4], [18, 52, 120, 255]);
        assert_eq!(after[after.len() - 4..], [18, 52, 120, 255]);
        assert!(s.prefs_frame().is_some());
        assert!(!unsafe { IsWindowVisible(s.hwnd).as_bool() });
    }

    #[test]
    fn prefs_shell_commands_are_local_to_the_settings_surface() {
        unsafe {
            let class = w!("DeskGlazePrefsCommandsTest");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(crate::surf_proc), lpszClassName: class,
                hInstance: GetModuleHandleW(None).unwrap().into(), ..Default::default()
            });
            let s = Surface::bare(class, true, 1.).unwrap();
            let panel = Surface::bare(class, true, 1.).unwrap();
            let ex = |h| GetWindowLongW(h, GWL_EXSTYLE) as u32;
            let before = ex(panel.hwnd);
            assert_ne!(before & WS_EX_TOOLWINDOW.0, 0);
            s.as_settings("DeskGlaze 设置").unwrap();
            let h = s.hwnd;
            assert_ne!(ex(h) & WS_EX_APPWINDOW.0, 0);
            assert_eq!(ex(h) & (WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE).0, 0);
            assert_ne!(GetWindowLongW(h, GWL_STYLE) as u32 & WS_MINIMIZEBOX.0, 0);
            assert_eq!(tasks::title_of(h), "DeskGlaze 设置");
            assert_eq!(before, ex(panel.hwnd));
            assert_eq!(before & WS_EX_APPWINDOW.0, 0);
            for (msg, arg) in [(WM_SYSCOMMAND, SC_MINIMIZE), (WM_SYSCOMMAND, SC_RESTORE), (WM_CLOSE, 0)] {
                SendMessageW(h, msg, Some(WPARAM(arg as usize)), Some(LPARAM(0)));
            }
            // 没有 App 的测试线程上 emit 只排队，WM_CLOSE 不能绕开保存直接销毁窗口。
            assert!(IsWindow(Some(h)).as_bool());
            let commands = QUEUE.with(|q| q.borrow_mut().drain(..).filter_map(|e| match e {
                Ev::PrefsWindow(id, cmd) if id == h.0 as isize => Some(cmd),
                _ => None,
            }).collect::<Vec<_>>());
            assert_eq!(commands, [SC_MINIMIZE, SC_RESTORE, SC_CLOSE]);
        }
    }
}
