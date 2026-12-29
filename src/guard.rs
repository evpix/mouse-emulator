//! Где разрешено включать режим прокрутки (Win+4): только когда курсор —
//! над окном запущенной программы, в котором есть прокрутка. Иначе
//! включение запрещено, а у курсора коротко всплывает предупреждение
//! (плашкой занимается overlay.rs).
//!
//! Две независимые проверки:
//! 1. Окно приложения — чистый X11: от окна под курсором находим
//!    клиентское окно (у него есть ICCCM-свойство WM_STATE; учитываем
//!    reparenting-менеджеры, заворачивающие клиента в свою «раму»),
//!    затем смотрим _NET_WM_WINDOW_TYPE: рабочий стол, панели, меню,
//!    всплывашки — это не окна приложений.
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
		let window = reply.child;
		if window == 0 || window == self.root {
			return None; // курсор на рабочем столе
		}
		// По ICCCM свойство WM_STATE есть только у клиентского окна — им и
		// опознаём «окно программы». Само окно под курсором может оказаться
		// клиентом (WM без reparenting, окна с CSD) — тогда всё просто.
		if self.has_wm_state(window) {
			return Some(window);
		}
		// Reparenting-менеджеры (xfwm4, metacity, kwin и почти все классические
		// WM) заворачивают клиент в свою «раму»: рама — потомок root, клиент —
		// её РЕБЁНОК, поэтому вверх по дереву от рамы до клиента не дойти.
		// Сначала поднимаемся до прямого потомка root (клиент или рама)…
		let mut top = window;
		for _ in 0..32 {
			let tree = self
				.conn
				.query_tree(top)
				.ok()?
				.reply()
				.ok()?;
			if tree.parent == 0 || tree.parent == self.root {
				break;
			}
			top = tree.parent;
			if self.has_wm_state(top) {
				return Some(top); // по пути попалось само клиентское окно
			}
		}
		if top == 0 || top == self.root {
			return None;
		}
		if self.has_wm_state(top) {
			return Some(top); // клиент без рамы (WM без reparenting)
		}
		// …и ищем WM_STATE среди детей рамы — именно так панели задач
		// (libwnck) находят клиентское окно под рамой менеджера.
		let tree = self
			.conn
			.query_tree(top)
			.ok()?
			.reply()
			.ok()?;
		for child in tree.children {
			if self.has_wm_state(child) {
				return Some(child);
			}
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

	/// Заголовок окна: _NET_WM_NAME (UTF-8), иначе WM_NAME (COMPOUND_TEXT —
	/// берём как байты). Читаем с запасом и срезаем хвостовые нули:
	/// заголовки сравниваются с именами accessible, лишний байт ломал бы
	/// совпадение.
	fn title_of(&self, window: Window) -> Option<String> {
		if let Some(reply) = self.property(window, self.net_wm_name, 256) {
			if !reply.value.is_empty() {
				return Some(trim_text(&reply.value));
			}
		}
		let reply = self.property(window, AtomEnum::WM_NAME, 256)?;
		Some(trim_text(&reply.value))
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

/// Байты свойства → строка без хвостовых нулей (WM_NAME завершается NUL).
fn trim_text(bytes: &[u8]) -> String {
	String::from_utf8_lossy(bytes)
		.trim_matches(|c: char| c == '\0' || c.is_whitespace())
		.to_owned()
}
