//! Эмуляция кнопок мыши через расширение XTest.
//! События генерируются на уровне X-сервера, поэтому приложения
//! воспринимают их как настоящую мышь.

use std::cell::Cell;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
	ConnectionExt as _, Keycode, Window, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT,
	KEY_RELEASE_EVENT,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;
use x11rb::CURRENT_TIME;

/// Сколько запись об эхе ждёт своего raw-события.
const ECHO_TTL: Duration = Duration::from_secs(2);
/// Как долго после первой копии эха ждём вторую (см. [`is_own_echo`]).
const ECHO_PAIR: Duration = Duration::from_millis(100);

/// Кнопки мыши в терминах протокола X11.
#[derive(Clone, Copy, Debug)]
pub enum Button {
	Left,
	Middle,
	Right,
}

impl Button {
	/// Номер кнопки: 1 — ЛКМ, 2 — СКМ, 3 — ПКМ.
	pub const fn code(self) -> u8 {
		match self {
			Button::Left => 1,
			Button::Middle => 2,
			Button::Right => 3,
		}
	}
}

/// Запись об одном нашем синтетическом нажатии/отпускании клавиши.
#[derive(Clone, Copy)]
struct Echo {
	event_type: u8,
	keycode: Keycode,
	at: Instant,
	/// Когда пришла первая копия эха (None — ещё не приходила).
	matched: Option<Instant>,
}

/// Общее состояние модификаторов: пишет поток X-событий (по raw-событиям),
/// читает и меняет Mouse при эмуляции кликов.
///
/// Raw-события отражают физические нажатия, поэтому held — физическая
/// истина: по ней решаем, какие модификаторы поднимать перед кликом
/// и какие возвращать после.
#[derive(Default)]
pub struct ModState {
	/// Модификаторы, физически зажатые сейчас (по raw-событиям).
	pub held: HashSet<Keycode>,
	/// Модификаторы, поднятые нами ради клика.
	pub lifted: HashSet<Keycode>,
	/// Наши синтетические нажатия клавиш, для которых ещё не пришло эхо.
	echo: Vec<Echo>,
}

/// Синтетическое нажатие или отпускание клавиши через XTest.
///
/// Сервер присылает нам собственное эхо как raw-событие с клавиатуры XTEST.
/// Запоминаем запрос ДО его отправки, чтобы поток X-событий узнал эхо.
pub fn fake_key(
	conn: &RustConnection,
	mods: &Mutex<ModState>,
	root: Window,
	event_type: u8,
	keycode: Keycode,
) {
	{
		let mut mods = mods.lock().unwrap();
		let now = Instant::now();
		mods.echo.retain(|e| now.duration_since(e.at) < ECHO_TTL);
		mods.echo.push(Echo {
			event_type,
			keycode,
			at: now,
			matched: None,
		});
	}
	// time = 0 (CurrentTime), координаты 0/0 — курсор не двигаем.
	let _ = xtest::fake_input(conn, event_type, keycode, 0, root, 0, 0, 0);
	let _ = conn.flush();
}

/// KeyCode без символов (NoSymbol): приложения его игнорируют, но окружение
/// считает «нажатой клавишей» — этим гасится одинокий тап Win.
fn find_noop_key(conn: &RustConnection) -> Option<Keycode> {
	let setup = conn.setup();
	let first = setup.min_keycode;
	let count = setup.max_keycode - first + 1;
	let reply = conn.get_keyboard_mapping(first, count).ok()?.reply().ok()?;
	let per = (reply.keysyms_per_keycode as usize).max(1);
	for (i, syms) in reply.keysyms.chunks(per).enumerate().rev() {
		if syms.iter().all(|&s| s == 0) {
			return Some(first + i as Keycode);
		}
	}
	None
}

/// Пришедшее raw-событие клавиши — эхо нашего синтетического ввода?
///
/// `from_xtest` — событие пришло с клавиатуры XTEST (источник — она).
/// Чужой синтетический ввод (xdotool и т.п.) тоже приходит оттуда, поэтому
/// одного устройства мало: сверяем ещё тип и клавишу с отправленными
/// запросами. Каждое нажатие даёт две копии raw-события (устройство и
/// его мастер), пока не действует наш захват; вторая копия расходует
/// запись, а не считается физическим нажатием.
pub fn is_own_echo(
	mods: &Mutex<ModState>,
	from_xtest: bool,
	event_type: u8,
	keycode: Keycode,
) -> bool {
	if !from_xtest {
		return false;
	}
	let mut mods = mods.lock().unwrap();
	let now = Instant::now();
	mods.echo.retain(|e| {
		now.duration_since(e.at) < ECHO_TTL
			&& e.matched
				.map_or(true, |m| now.duration_since(m) < ECHO_PAIR)
	});
	match mods
		.echo
		.iter()
		.position(|e| e.event_type == event_type && e.keycode == keycode)
	{
		Some(index) => {
			if mods.echo[index].matched.is_some() {
				mods.echo.remove(index);
			} else {
				mods.echo[index].matched = Some(now);
			}
			true
		}
		None => false,
	}
}

pub struct Mouse {
	conn: Arc<RustConnection>,
	root: Window,
	mods: Arc<Mutex<ModState>>,
	/// Сколько эмулируемых кнопок зажато прямо сейчас.
	buttons_down: Cell<u8>,
	/// KeyCode без символов (NoSymbol) для гашения одинокого тапа Win.
	noop_key: Option<Keycode>,
}

impl Mouse {
	pub fn new(conn: Arc<RustConnection>, root: Window, mods: Arc<Mutex<ModState>>) -> Self {
		let noop_key = find_noop_key(&conn);
		Self {
			conn,
			root,
			mods,
			buttons_down: Cell::new(0),
			noop_key,
		}
	}

	pub fn press(&self, button: Button) {
		self.buttons_down
			.set(self.buttons_down.get().saturating_add(1));
		// Снимаем свой активный захват клавиатуры ДО клика: иначе меню и
		// приложения не могут забрать grab/фокус, и клик выходит «частичным».
		let _ = self.conn.ungrab_keyboard(CURRENT_TIME);
		self.lift_modifiers();
		self.fake(BUTTON_PRESS_EVENT, button.code());
	}

	pub fn release(&self, button: Button) {
		let _ = self.conn.ungrab_keyboard(CURRENT_TIME);
		self.lift_modifiers();
		self.fake(BUTTON_RELEASE_EVENT, button.code());
		self.buttons_down
			.set(self.buttons_down.get().saturating_sub(1));
		// Модификаторы НЕ возвращаем синтетическим нажатием: именно этот
		// возврат «тапал» Win для окружения и оставлял клавиши залипшими.
		// Поднятые клавиши, отпущенные физически, просто забываем.
		let mut mods = self.mods.lock().unwrap();
		let ModState { held, lifted, .. } = &mut *mods;
		lifted.retain(|kc| held.contains(kc));
	}

	/// Временно отпустить зажатые модификаторы (прежде всего Win/Super),
	/// чтобы клик ушёл без Mod4 в state — как от настоящей мыши.
	fn lift_modifiers(&self) {
		let to_release: Vec<Keycode> = {
			let mut mods = self.mods.lock().unwrap();
			let ModState { held, lifted, .. } = &mut *mods;
			held.iter()
				.copied()
				.filter(|kc| lifted.insert(*kc))
				.collect()
		};
		if to_release.is_empty() {
			return;
		}
		// Гасим «одинокий Win» у окружения: пока Win ещё зажат, шлём пустую
		// клавишу (NoSymbol). DE видит сочетание Win+клавиша и не открывает
		// обзор/меню по отпусканию Win.
		if let Some(kc) = self.noop_key {
			fake_key(&self.conn, &self.mods, self.root, KEY_PRESS_EVENT, kc);
			fake_key(&self.conn, &self.mods, self.root, KEY_RELEASE_EVENT, kc);
		}
		for kc in to_release {
			fake_key(&self.conn, &self.mods, self.root, KEY_RELEASE_EVENT, kc);
		}
	}

	/// На выходе: поднятые модификаторы не возвращаем — всё должно быть
	/// гарантированно отпущено, иначе Win «залипнет» после завершения.
	pub fn drop_modifiers(&self) {
		let lifted: Vec<Keycode> = self.mods.lock().unwrap().lifted.drain().collect();
		for kc in lifted {
			fake_key(&self.conn, &self.mods, self.root, KEY_RELEASE_EVENT, kc);
		}
	}

	/// Один «щелчок» колеса: кнопка 4 — вверх, 5 — вниз.
	pub fn wheel(&self, up: bool) {
		let code = if up { 4 } else { 5 };
		self.fake(BUTTON_PRESS_EVENT, code);
		self.fake(BUTTON_RELEASE_EVENT, code);
	}

	fn fake(&self, event_type: u8, code: u8) {
		// time = 0 (CurrentTime), координаты 0/0 — курсор не двигаем.
		let _ = xtest::fake_input(&*self.conn, event_type, code, 0, self.root, 0, 0, 0);
		let _ = self.conn.flush();
	}
}
