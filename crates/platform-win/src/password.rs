//! Наблюдение за полями пароля через UI Automation (`IsPassword`). Работает в своём потоке:
//! COM-запросы к чужим процессам могут подвисать, поток хука их ждать не должен.
//!
//! Поток проверяет фокус сразу после «тычка» (щелчок, Tab, смена окна) и раз в
//! [`POLL_INTERVAL`] на всякий случай: в браузере фокус переходит между полями внутри одного окна.
//! Заодно узнаёт сайт открытой страницы (см. [`crate::site`]) — для запрета на отдельных сайтах.

use crate::layout::foreground_window;
use crate::site::{Browsers, SiteFinder};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

const POLL_INTERVAL: Duration = Duration::from_millis(300);

#[derive(Default)]
pub struct PasswordWatch {
    /// Фокус сейчас в поле пароля.
    pub in_password: AtomicBool,
    /// Окно браузера и сайт страницы, где сейчас фокус. Только в памяти.
    site: Mutex<Option<(isize, String)>>,
    poke: Mutex<bool>,
    wake: Condvar,
    stop: AtomicBool,
}

impl PasswordWatch {
    /// Запускает поток наблюдения. Если UI Automation недоступна, флаг просто остаётся `false`.
    pub fn start(browsers: Browsers) -> Arc<PasswordWatch> {
        let watch = Arc::new(PasswordWatch::default());
        let w = Arc::clone(&watch);
        let _ = std::thread::Builder::new().name("switcher-password".into()).spawn(move || w.run(browsers));
        watch
    }

    /// Сайт страницы с фокусом в окне `window`. Дёшево, можно звать из хука.
    pub fn site(&self, window: isize) -> Option<String> {
        let site = self.site.lock().unwrap_or_else(|e| e.into_inner());
        site.as_ref().filter(|(w, _)| *w == window).map(|(_, s)| s.clone())
    }

    /// Проверить фокус как можно скорее. Дёшево, можно звать из хука.
    pub fn poke(&self) {
        if let Ok(mut p) = self.poke.try_lock() {
            *p = true;
            self.wake.notify_one();
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.poke();
    }

    fn run(&self, browsers: Browsers) {
        let automation: IUIAutomation = unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                return;
            }
            match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
                Ok(a) => a,
                Err(_) => return,
            }
        };
        let mut sites = SiteFinder::new(&automation, browsers).ok();
        while !self.stop.load(Ordering::Relaxed) {
            let window = foreground_window();
            let focused = unsafe { automation.GetFocusedElement() };
            let is_password = focused
                .as_ref()
                .is_ok_and(|e| unsafe { e.CurrentIsPassword() }.is_ok_and(|b| b.as_bool()));
            self.in_password.store(is_password, Ordering::Relaxed);
            // Не ответили про фокус — оставляем прежнее: разовый сбой не повод снимать запрет.
            if let (Some(sites), Ok(focused)) = (&mut sites, &focused) {
                let site = sites.find(&automation, window, focused);
                // Окно сменилось, пока искали, — ответ уже не про него.
                if foreground_window() == window {
                    *self.site.lock().unwrap_or_else(|e| e.into_inner()) = site.map(|s| (window, s));
                }
            }
            let guard = self.poke.lock().unwrap_or_else(|e| e.into_inner());
            let (mut guard, _) = self
                .wake
                .wait_timeout_while(guard, POLL_INTERVAL, |poked| !*poked)
                .unwrap_or_else(|e| e.into_inner());
            *guard = false;
        }
    }
}
