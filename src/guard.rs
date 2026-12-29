//! Где разрешено включать режим прокрутки (Win+4): только когда курсор —
//! над окном запущенной программы, в котором есть прокрутка. Иначе
//! включение запрещено, а у курсора коротко всплывает предупреждение
//! (плашкой занимается overlay.rs).
//!
//! Две независимые проверки:
//! 1. Окно приложения — чистый X11: от окна под курсором поднимаемся
//!    до клиентского окна (у него есть ICCCM-свойство WM_STATE), затем
//!    смотрим _NET_WM_WINDOW_TYPE: рабочий стол, панели, меню, всплывашки
//!    — это не окна приложений.
//! 2. Прокрутка — accessibility-шиина AT-SPI (D-Bus): приложение само
//!    сообщает о своих областях прокрутки. Шина недоступна или окно в ней
//!    не нашлось — включение не блокируем: ложный запрет хуже.

use std::sync::Arc;

use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, GetPropertyReply, Window};
use x11rb::rust_connection::RustConnection;

use crate::a11y::{A11y, WinInfo};

/// Причина, почему режим прокрутки включить нельзя.
#[derive(Clone, Copy, Debug)]
pub enum Deny {
	/// Курсор не над окном приложения: рабочий стол, панель, меню, декорация…
	NotAppWindow,
	/// Окно приложения, но прокручивать в нём нечего.
	NotScrollable,
}

impl Deny {
	/// Столько плашек предупреждения в overlay.rs — по одной на причину.
	pub const COUNT: usize = 2;
}

pub struct Guard {
	conn: Arc<RustConnection>,
	root: Window,
	/// Клиентское окно опознаём по свойству WM_STATE (ICCCM).
	wm_state: Atom,
	/// _NET_WM_NAME — заголовок в UTF-8 (WM_NAME — запасной вариант).
	net_wm_name: Atom,
	/// _NET_WM_WINDOW_TYPE — тип окна по EWMH.
	window_type: Atom,
	/// Типы окон рабочего окружения, а не приложений.
	shell_types: Vec<Atom>,
	/// Проверка «есть ли прокрутка» через accessibility-шину.
	a11y: A11y,
}

impl Guard {
	pub fn new(conn: Arc<RustConnection>, root: Window) -> Self {
		/// EWMH-типы, не являющиеся окнами приложений.
		const SHELL_TYPES: [&[u8]; 11] = [
			b"_NET_WM_WINDOW_TYPE_DESKTOP",
			b"_NET_WM_WINDOW_TYPE_DOCK",
			b"_NET_WM_WINDOW_TYPE_TOOLBAR",
			b"_NET_WM_WINDOW_TYPE_MENU",
			b"_NET_WM_WINDOW_TYPE_SPLASH",
			b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
			b"_NET_WM_WINDOW_TYPE_POPUP_MENU",
			b"_NET_WM_WINDOW_TYPE_TOOLTIP",
			b"_NET_WM_WINDOW_TYPE_NOTIFICATION",
			b"_NET_WM_WINDOW_TYPE_COMBO",
			b"_NET_WM_WINDOW_TYPE_DND",
		];
		let atom = |name: &[u8]| {
			conn.intern_atom(false, name)
				.ok()
				.and_then(|cookie| cookie.reply().ok())
				.map(|reply| reply.atom)
				.unwrap_or(0)
		};
		let wm_state = atom(b"WM_STATE");
		let net_wm_name = atom(b"_NET_WM_NAME");
		let window_type = atom(b"_NET_WM_WINDOW_TYPE");
		let shell_types = SHELL_TYPES.iter().map(|&name| atom(name)).collect();
		Self {
			conn,
			root,
			wm_state,
			net_wm_name,
			window_type,
			shell_types,
			a11y: A11y::default(),
		}
	}

	/// Можно ли включить режим прокрутки под текущим курсором?
	pub fn check_scroll(&mut self) -> Result<(), Deny> {
		let Some(window) = self.window_under_cursor() else {
			return Err(Deny::NotAppWindow);
		};
		if self.type_is_shell(window) {
			return Err(Deny::NotAppWindow);
		}
		let info = self.win_info(window);
		match self.a11y.scrollable(info) {
			Some(false) => Err(Deny::NotScrollable),
			// Прокрутка есть или проверить не удалось — не блокируем.
			_ => Ok(()),
		}
	}

	/// Клиентское окно приложения под курсором; None — рабочий стол,
	/// панель, меню, декорации окна и прочее «не окно программы».
	fn window_under_cursor(&self) -> Option<Window> {
		let reply = self
			.conn
			.query_pointer(self.root)
			.ok()?
			.reply()
			.ok()?;
		let mut window = reply.child;
		if window == 0 || window == self.root {
			return None; // курсор на рабочем столе
		}
		// Поднимаемся до клиентского окна: по ICCCM только у него есть
		// WM_STATE. Рамки reparenting-менеджеров, попапы и всплывашки
		// его не имеют, и проверка их отсекает.
		for _ in 0..32 {
			if window == 0 || window == self.root {
				return None;
			}
			if self.has_wm_state(window) {
				return Some(window);
			}
			window = self
				.conn
				.query_tree(window)
				.ok()?
				.reply()
				.ok()?
				.parent;
		}
		None
	}

	fn has_wm_state(&self, window: Window) -> bool {
		self.property(window, self.wm_state, 1)
			.map(|reply| !reply.value.is_empty())
			.unwrap_or(false)
	}

	/// Окно относится к окружению (рабочий стол, панель, меню…), а не к
	/// приложению? Отсутствие типа — не признак «оболочки»: старые
	/// не-EWMH клиенты (xterm и т. п.) — тоже окна приложений.
	fn type_is_shell(&self, window: Window) -> bool {
		let Some(reply) = self.property(window, self.window_type, 16) else {
			return false;
		};
		reply
			.value32()
			.map(|mut types| types.any(|t| self.shell_types.contains(&t)))
			.unwrap_or(false)
	}

	fn win_info(&self, window: Window) -> WinInfo {
		let title = self.title_of(window).unwrap_or_default();
		let classes = self.classes_of(window).unwrap_or_default();
		WinInfo { title, classes }
	}

	/// Заголовок окна: _NET_WM_NAME (UTF-8), иначе WM_NAME.
	fn title_of(&self, window: Window) -> Option<String> {
		if let Some(reply) = self.property(window, self.net_wm_name, 64) {
			if !reply.value.is_empty() {
				return Some(String::from_utf8_lossy(&reply.value).into_owned());
			}
		}
		let reply = self.property(window, AtomEnum::WM_NAME, 64)?;
		Some(String::from_utf8_lossy(&reply.value).into_owned())
	}

	/// WM_CLASS: имя и класс программы (два слова через нулевой байт).
	fn classes_of(&self, window: Window) -> Option<Vec<String>> {
		let reply = self.property(window, AtomEnum::WM_CLASS, 64)?;
		let value = String::from_utf8_lossy(&reply.value);
		Some(
			value
				.split('\0')
				.filter(|s| !s.is_empty())
				.map(str::to_string)
				.collect(),
		)
	}

	/// Прочитать свойство окна (значение до len 32-битных слов).
	fn property(&self, window: Window, property: impl Into<Atom>, len: u32) -> Option<GetPropertyReply> {
		self.conn
			.get_property(false, window, property, AtomEnum::ANY, 0, len)
			.ok()?
			.reply()
			.ok()
	}
}
