//! Сайт открытой страницы браузера через UI Automation: адрес отдаёт сам «документ», внутри
//! которого находится поле с фокусом. Фокус в адресной строке — документа над ним нет, сайта тоже.
//!
//! Запросы идут в чужой процесс, поэтому живут в потоке наблюдения за полями пароля.

use std::time::{Duration, Instant};
use windows::core::Result;
use windows::Win32::UI::Accessibility::{
    IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement, IUIAutomationTreeWalker,
    IUIAutomationValuePattern, UIA_ControlTypePropertyId, UIA_DocumentControlTypeId, UIA_ValuePatternId,
};

/// Предел подъёма по дереву: страницы бывают глубокими, но не бесконечными.
const MAX_DEPTH: usize = 256;

/// Как часто искать страницу заново, если фокус стоит на месте, а страницы над ним не нашлось.
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Как распознать браузер по имени exe и достать сайт из адреса — решает приложение.
#[derive(Clone, Copy)]
pub struct Browsers {
    pub is_browser: fn(&str) -> bool,
    pub site_of: fn(&str) -> Option<String>,
}

pub(crate) struct SiteFinder {
    walker: IUIAutomationTreeWalker,
    cache: IUIAutomationCacheRequest,
    browsers: Browsers,
    /// Последнее окно и браузер ли это: узнавать процесс на каждой проверке незачем.
    window: (isize, bool),
    /// Последний элемент с фокусом и его страница: пока фокус на месте, по дереву не ходим.
    last: Option<(IUIAutomationElement, Option<IUIAutomationElement>)>,
    /// Когда в последний раз искали страницу по дереву.
    searched: Instant,
}

impl SiteFinder {
    pub fn new(automation: &IUIAutomation, browsers: Browsers) -> Result<Self> {
        unsafe {
            let cache = automation.CreateCacheRequest()?;
            cache.AddProperty(UIA_ControlTypePropertyId)?;
            Ok(SiteFinder {
                walker: automation.ControlViewWalker()?,
                cache,
                browsers,
                window: (0, false),
                last: None,
                searched: Instant::now(),
            })
        }
    }

    /// Сайт страницы, в которой находится `focused`.
    pub fn find(
        &mut self,
        automation: &IUIAutomation,
        window: isize,
        focused: &IUIAutomationElement,
    ) -> Option<String> {
        if self.window.0 != window {
            let browser = crate::process::foreground_exe().is_some_and(|e| (self.browsers.is_browser)(&e));
            self.window = (window, browser);
            self.last = None;
        }
        if !self.window.1 {
            return None;
        }
        if let Some((element, page)) = &self.last {
            let same = unsafe { automation.CompareElements(element, focused) }.is_ok_and(|b| b.as_bool());
            if same {
                match page {
                    // Страница могла смениться — адрес перечитываем; пропала — ищем заново.
                    Some(page) => {
                        if let Some(site) = self.site_of(page) {
                            return Some(site);
                        }
                    }
                    // Вне страницы — ответ прежний, но изредка перепроверяем: могла догрузиться.
                    None if self.searched.elapsed() < RETRY_INTERVAL => return None,
                    None => {}
                }
            }
        }
        let found = self.topmost_page(focused);
        self.searched = Instant::now();
        self.last = Some((focused.clone(), found.as_ref().map(|(page, _)| page.clone())));
        found.map(|(_, site)| site)
    }

    /// Самая внешняя страница: игра часто живёт во встроенном фрейме с чужого адреса, а сайт
    /// для человека — тот, что в адресной строке.
    fn topmost_page(&self, focused: &IUIAutomationElement) -> Option<(IUIAutomationElement, String)> {
        let mut found = None;
        let mut next = unsafe { focused.BuildUpdatedCache(&self.cache) }.ok();
        for _ in 0..MAX_DEPTH {
            let Some(element) = next else { break };
            if unsafe { element.CachedControlType() }.is_ok_and(|t| t == UIA_DocumentControlTypeId) {
                if let Some(site) = self.site_of(&element) {
                    found = Some((element.clone(), site));
                }
            }
            next = unsafe { self.walker.GetParentElementBuildCache(&element, &self.cache) }.ok();
        }
        found
    }

    fn site_of(&self, page: &IUIAutomationElement) -> Option<String> {
        let url = unsafe {
            page.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .and_then(|v| v.CurrentValue())
                .ok()?
        };
        (self.browsers.site_of)(&url.to_string())
    }
}
