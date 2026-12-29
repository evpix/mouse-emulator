//! Win+1/2/3 → кнопки мыши, Win+4 → режим прокрутки в X.org.
//! Фоновая программа с иконкой в трее (единственный пункт — «Выключить»).
//!
//! Win+4 включается только над окном запущенной программы, в котором
//! есть прокрутка (проверяет guard.rs через X11 и accessibility-шину),
//! иначе — короткое уведомление у курсора.

mod a11y;
mod guard;
mod icon;
mod logic;
mod mouse;
mod overlay;
mod scroll;
mod tray;
mod x11;

use std::collections::HashSet;
use std::error::Error;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
	AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GrabMode, GrabStatus,
	Keycode, Window, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::CURRENT_TIME;

use guard::Guard;
use logic::Logic;
use mouse::{fake_key, is_own_echo, Button, ModState, Mouse};
use overlay::Overlay;
use scroll::{ScrollState, TICK};
use x11::{Hotkeys, XContext};

/// Сообщения, которые обрабатывает главный цикл.
pub enum AppEvent {
	KeyPress(Button),
	KeyRelease(Button),
	ScrollPress,
	ScrollRelease,
	Expose,
	Quit,
	XDisconnected,
}

fn main() -> Result<(), Box<dyn Error>> {
	let (ctx, hotkeys) = XContext::init()?;
	// Состояние модификаторов (что зажато, что мы временно подняли):
	// обновляет поток X-событий, использует Mouse при эмуляции кликов.
	let mod_state: Arc<Mutex<ModState>> = Arc::new(Mutex::new(ModState::default()));
	let mouse = Mouse::new(ctx.conn.clone(), ctx.root, mod_state.clone());
	let (tx, rx) = mpsc::channel();

	// Отдельный поток читает X-события и пересылает их в главный цикл.
	{
		let conn = ctx.conn.clone();
		let tx = tx.clone();
		let root = ctx.root;
		thread::spawn(move || x_event_loop(conn, hotkeys, tx, mod_state, root));
	}

	// Иконка в трее; если трей недоступен — работаем без неё.
	let tray_handle = match tray::AppTray::launch(tx.clone(), icon::load()) {
		Ok(handle) => Some(handle),
		Err(e) => {
			eprintln!("Трей недоступен ({e}); выход — Ctrl+C.");
			None
		}
	};

	// Ctrl+C — корректный выход с отпусканием кнопок.
	{
		let tx = tx.clone();
		ctrlc::set_handler(move || {
			let _ = tx.send(AppEvent::Quit);
		})?;
	}

	eprintln!("Win+1 — ЛКМ, Win+2 — СКМ, Win+3 — ПКМ, Win+4 — режим прокрутки (только над окном с прокруткой). Выход: меню трея или Ctrl+C.");

	let mut logic = Logic::new();
	let mut scroll = ScrollState::new();
	let mut overlay = Overlay::new(ctx.conn.clone(), ctx.root)?;
	let mut guard = Guard::new(ctx.conn.clone(), ctx.root);
	// Зажата ли сейчас Win+4: гасит дубликаты двух каналов (XGrabKey +
	// XI2 raw) и автоповтор — на одно нажатие одно действие.
	let mut scroll_key_down = false;

	loop {
		// По таймеру опрашиваем курсор (режим прокрутки) и гасим плашку
		// уведомления; иначе просто ждём события.
		let event = if scroll.is_active() || overlay.notify_visible() {
			match rx.recv_timeout(TICK) {
				Ok(event) => Some(event),
				Err(RecvTimeoutError::Timeout) => None,
				Err(RecvTimeoutError::Disconnected) => break,
			}
		} else {
			match rx.recv() {
				Ok(event) => Some(event),
				Err(_) => break,
			}
		};
		match event {
			Some(AppEvent::KeyPress(button)) => logic.on_key_press(button, &mouse),
			Some(AppEvent::KeyRelease(button)) => logic.on_key_release(button, &mouse),
			Some(AppEvent::ScrollPress) => {
				if !scroll_key_down {
					scroll_key_down = true;
					if scroll.is_active() {
						// Выключение разрешено всегда — иначе из режима не выйти.
						scroll.on_press(&ctx.conn, ctx.root, &mut overlay);
					} else {
						// Включение — только там, где есть что прокручивать.
						match guard.check_scroll() {
							Ok(()) => scroll.on_press(&ctx.conn, ctx.root, &mut overlay),
							Err(deny) => overlay.notify(deny),
						}
					}
				}
			}
			Some(AppEvent::ScrollRelease) => scroll_key_down = false,
			Some(AppEvent::Expose) => overlay.redraw(),
			Some(AppEvent::Quit) | Some(AppEvent::XDisconnected) => break,
			None => {
				scroll.tick(&ctx.conn, ctx.root, &mouse);
				overlay.notify_tick();
			}
		}
	}

	// Cleanup: отпускаем кнопки, гасим оверлей, снимаем захваты, гасим трей.
	scroll.stop(&mut overlay);
	overlay.destroy();
	logic.release_all(&mouse);
	// И поднятые модификаторы не возвращаем — пусть всё будет отпущено.
	mouse.drop_modifiers();
	ctx.ungrab_all();
	if let Some(handle) = tray_handle {
		handle.shutdown().wait();
	}
	Ok(())
}

/// Данные, нужные потоку X-событий для обработки одной клавиши.
struct RawContext<'a> {
	conn: &'a RustConnection,
	mods: &'a Mutex<ModState>,
	hotkeys: &'a Hotkeys,
	root: Window,
}

fn x_event_loop(
	conn: Arc<RustConnection>,
	hotkeys: Hotkeys,
	tx: Sender<AppEvent>,
	mod_state: Arc<Mutex<ModState>>,
	root: Window,
) {
	// Цифры, «съеденные» захватом из-за залипшего модификатора и
	// пересланные приложению нашим синтетическим нажатием.
	let mut swallowed: HashSet<Keycode> = HashSet::new();
	let mut digits_grabbed = false;
	// Фокусное окно Whisker Menu, пока мы держим на нём захваты.
	let mut menu_focus: Option<Window> = None;
	let ctx = RawContext {
		conn: &conn,
		mods: &mod_state,
		hotkeys: &hotkeys,
		root,
	};
	// Смена активного окна (xfwm4 обновляет _NET_ACTIVE_WINDOW на root):
	// Whisker Menu может открыться уже после того, как мы зажали Win и
	// поставили захваты на root — тогда первая же Win+цифра активировала бы
	// статический захват на root и прислала меню FocusOut. Следим за
	// фокусом, пока Win зажата, и вовремя переводим захваты.
	let net_active_window = conn
		.intern_atom(true, b"_NET_ACTIVE_WINDOW")
		.ok()
		.and_then(|c| c.reply().ok())
		.map(|r| r.atom);
	if net_active_window.is_some() {
		let _ = conn.change_window_attributes(
			root,
			&ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
		);
		let _ = conn.flush();
	}
	loop {
		let event = match conn.wait_for_event() {
			Ok(event) => event,
			Err(_) => {
				let _ = tx.send(AppEvent::XDisconnected);
				return;
			}
		};
		let from_xtest = hotkeys.xtest_keyboard;
		let message: Option<AppEvent> = match event {
			// Классический канал: события приходят к нам, пока действует
			// наш пассивный захват Win+цифра.
			Event::KeyPress(e) => core_press(&ctx, &mut swallowed, e.detail),
			Event::KeyRelease(e) => map_release(&hotkeys, e.detail),
			// Raw-канал: работает и во время grab'ов меню. Отражает
			// физические нажатия — это истина о состоянии модификаторов.
			Event::XinputRawKeyPress(e) => {
				let kc = e.detail as Keycode;
				if is_own_echo(
					&mod_state,
					from_xtest == Some(e.sourceid),
					KEY_PRESS_EVENT,
					kc,
				) {
					None
				} else {
					raw_press(&ctx, &mut digits_grabbed, &mut menu_focus, kc)
				}
			}
			Event::XinputRawKeyRelease(e) => {
				let kc = e.detail as Keycode;
				if is_own_echo(
					&mod_state,
					from_xtest == Some(e.sourceid),
					KEY_RELEASE_EVENT,
					kc,
				) {
					None
				} else {
					raw_release(
						&ctx,
						&mut swallowed,
						&mut digits_grabbed,
						&mut menu_focus,
						kc,
					)
				}
			}
			Event::PropertyNotify(e) => {
				// Активное окно сменилось, пока Win зажата: возможно,
				// открылось/закрылось Whisker Menu — синхронизируем захваты.
				if Some(e.atom) == net_active_window {
					sync_menu_grabs(&ctx, &mut digits_grabbed, &mut menu_focus);
				}
				None
			}
			Event::Expose(_) => Some(AppEvent::Expose),
			_ => None,
		};
		if let Some(message) = message {
			if tx.send(message).is_err() {
				return; // главный цикл завершился
			}
		}
	}
}

fn is_hotkey(hotkeys: &Hotkeys, kc: Keycode) -> bool {
	hotkeys.buttons.contains_key(&kc) || hotkeys.scroll_key == Some(kc)
}

/// Модификатор в широком смысле: и клавиши из карты модификаторов, и Win.
fn is_modifier(hotkeys: &Hotkeys, kc: Keycode) -> bool {
	hotkeys.modifier_keys.contains(&kc) || hotkeys.super_keys.contains(&kc)
}

/// Зажат ли физически Win/Super (по raw-данным).
fn super_is_down(hotkeys: &Hotkeys, mods: &Mutex<ModState>) -> bool {
	let held = &mods.lock().unwrap().held;
	hotkeys.super_keys.iter().any(|kc| held.contains(kc))
}

/// Raw-нажатие физической клавиши.
fn raw_press(
	ctx: &RawContext,
	digits_grabbed: &mut bool,
	menu_focus: &mut Option<Window>,
	kc: Keycode,
) -> Option<AppEvent> {
	let (super_down, grab_now) = {
		let mut mods = ctx.mods.lock().unwrap();
		let was = ctx.hotkeys.super_keys.iter().any(|s| mods.held.contains(s));
		if is_modifier(ctx.hotkeys, kc) {
			mods.lifted.remove(&kc);
			mods.held.insert(kc);
		}
		let now = ctx.hotkeys.super_keys.iter().any(|s| mods.held.contains(s));
		(now, !was && now)
	};
	if grab_now && !*digits_grabbed {
		*digits_grabbed = true;
		// Whisker Menu (XFCE + xfwm4) прячется по любому FocusOut, а активация
		// нашего пассивного захвата Win+цифра шлёт фокусному окну меню
		// FocusOut(NotifyGrab) — меню закрывается раньше, чем доходит клик.
		// Пока фокус на меню, работаем с его «окном фокуса»: активный захват
		// на нём гасит и статические Win+цифра на root, а пассивный ловит
		// тапы и автоповтор после отпускания кнопки мыши. Уведомления о
		// захвате на этом окне GDK игнорирует — FocusOut до меню не доходит.
		match whisker_focus_window(ctx) {
			Some(focus_win) => {
				*menu_focus = Some(focus_win);
				grab_digits_on(ctx, focus_win);
				let _ = grab_keyboard_on(ctx, focus_win);
			}
			// Меню нет: обычный путь — «голые» цифры на root, чтобы они не
			// утекали в приложение, пока Super поднят нами ради чистого клика.
			None => grab_digits(ctx),
		}
	}
	if super_down {
		map_press(ctx.hotkeys, kc)
	} else {
		None
	}
}

/// Raw-отпускание физической клавиши.
fn raw_release(
	ctx: &RawContext,
	swallowed: &mut HashSet<Keycode>,
	digits_grabbed: &mut bool,
	menu_focus: &mut Option<Window>,
	kc: Keycode,
) -> Option<AppEvent> {
	if is_modifier(ctx.hotkeys, kc) {
		let ungrab_now = {
			let mut mods = ctx.mods.lock().unwrap();
			mods.lifted.remove(&kc);
			mods.held.remove(&kc);
			!ctx.hotkeys.super_keys.iter().any(|s| mods.held.contains(s))
		};
		if ungrab_now && *digits_grabbed {
			*digits_grabbed = false;
			ungrab_digits(ctx);
			if let Some(focus_win) = menu_focus.take() {
				// Win отпущен: снимаем и захваты с окна фокуса меню.
				// mouse.press уже снимал активный захват ради клика —
				// повторное снятие безвредно.
				ungrab_digits_on(ctx, focus_win);
				let _ = ctx.conn.ungrab_keyboard(CURRENT_TIME);
				let _ = ctx.conn.flush();
			}
		}
		return None;
	}
	if swallowed.remove(&kc) {
		fake_key(ctx.conn, ctx.mods, ctx.root, KEY_RELEASE_EVENT, kc);
		return None;
	}
	map_release(ctx.hotkeys, kc)
}

/// Захватить цифры без Super, пока Win физически зажат: серверный Super
/// поднят нами ради чистого клика, поэтому обычный захват Win+цифра не
/// сработает — цифры надо перехватывать «голыми».
fn grab_digits(ctx: &RawContext) {
	for &kc in &ctx.hotkeys.digit_codes {
		for &extra in &ctx.hotkeys.lock_variants {
			let _ = ctx
				.conn
				.grab_key(false, ctx.root, extra, kc, GrabMode::ASYNC, GrabMode::ASYNC);
		}
	}
	let _ = ctx.conn.flush();
}

fn ungrab_digits(ctx: &RawContext) {
	for &kc in &ctx.hotkeys.digit_codes {
		for &extra in &ctx.hotkeys.lock_variants {
			let _ = ctx.conn.ungrab_key(kc, ctx.root, extra);
		}
	}
	let _ = ctx.conn.flush();
}

/// Взять клавиатуру активным захватом на окно фокуса Whisker Menu.
/// Пока он действует, пассивные захваты (в том числе наши статические
/// Win+цифра на root) не активируются вовсе, а события клавиш приходят
/// к нам — как при активации обычного захвата.
fn grab_keyboard_on(ctx: &RawContext, window: Window) -> bool {
	let ok = ctx
		.conn
		.grab_keyboard(
			false,
			window,
			CURRENT_TIME,
			GrabMode::ASYNC,
			GrabMode::ASYNC,
		)
		.ok()
		.and_then(|cookie| cookie.reply().ok())
		.map(|reply| reply.status == GrabStatus::SUCCESS)
		.unwrap_or(false);
	let _ = ctx.conn.flush();
	ok
}

/// Пассивно захватить «голые» цифры на указанном окне — аналог
/// [`grab_digits`], но окно захвата не root, а фокусное окно меню.
fn grab_digits_on(ctx: &RawContext, window: Window) {
	for &kc in &ctx.hotkeys.digit_codes {
		for &extra in &ctx.hotkeys.lock_variants {
			let _ = ctx
				.conn
				.grab_key(false, window, extra, kc, GrabMode::ASYNC, GrabMode::ASYNC);
		}
	}
	let _ = ctx.conn.flush();
}

/// Снять пассивный захват цифр с указанного окна (парный к [`grab_digits_on`]).
fn ungrab_digits_on(ctx: &RawContext, window: Window) {
	for &kc in &ctx.hotkeys.digit_codes {
		for &extra in &ctx.hotkeys.lock_variants {
			let _ = ctx.conn.ungrab_key(kc, window, extra);
		}
	}
	let _ = ctx.conn.flush();
}

/// Окно — Whisker Menu? Меню опознаём по WM_NAME: whiskermenu ставит
/// непереводимый заголовок «Whisker Menu» именно для опознания его WM.
fn window_is_whisker_menu(conn: &RustConnection, window: Window) -> bool {
	conn.get_property(false, window, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 64)
		.ok()
		.and_then(|cookie| cookie.reply().ok())
		.map(|reply| reply.value.as_slice() == "Whisker Menu".as_bytes())
		.unwrap_or(false)
}

/// Фокусное окно Whisker Menu, если фокус сейчас на нём.
///
/// xfwm4 фокусирует меню через WM_TAKE_FOCUS, и GTK ставит X-фокус не на
/// само окно меню, а на его скрытое InputOnly-«окно фокуса» — потомка
/// меню (gdk: create_focus_window). Нужно именно оно: уведомления о
/// захвате, взятом на этом окне, приходят только ему, а GDK их
/// игнорирует (original == focus_window), поэтому меню не видит FocusOut
/// и не прячется. Захват на самом окне меню так не работает: GDK
/// обрабатывает его FocusOut, и меню скрывается.
fn whisker_focus_window(ctx: &RawContext) -> Option<Window> {
	let focus = ctx.conn.get_input_focus().ok()?.reply().ok()?.focus;
	if focus == 0 || focus == 1 || focus == ctx.root {
		return None;
	}
	let mut w = focus;
	for _ in 0..16 {
		if window_is_whisker_menu(ctx.conn, w) {
			// Фокус должен стоять на потомке меню (окне фокуса GDK),
			// а не на самом меню.
			return if w == focus { None } else { Some(focus) };
		}
		let Some(tree) = ctx.conn.query_tree(w).ok().and_then(|c| c.reply().ok()) else {
			return None;
		};
		if tree.parent == 0 || tree.parent == ctx.root {
			return None; // дошли до toplevel — заголовка меню не было
		}
		w = tree.parent;
	}
	None
}

/// Пока Win зажата, фокус мог смениться уже после того, как мы расставили
/// захваты: Whisker Menu могло открыться поверх (Win зажата раньше), а
/// могло закрыться нашим же кликом. Вызывается по смене активного окна
/// (_NET_ACTIVE_WINDOW на root) и синхронизирует захваты с фокусом.
fn sync_menu_grabs(ctx: &RawContext, digits_grabbed: &mut bool, menu_focus: &mut Option<Window>) {
	if !*digits_grabbed || !super_is_down(ctx.hotkeys, ctx.mods) {
		return;
	}
	let whisker = whisker_focus_window(ctx);
	if whisker == *menu_focus {
		return;
	}
	if let Some(old) = menu_focus.take() {
		// Фокус ушёл с меню: вернуть «голые» цифры на root.
		ungrab_digits_on(ctx, old);
		let _ = ctx.conn.ungrab_keyboard(CURRENT_TIME);
		let _ = ctx.conn.flush();
		grab_digits(ctx);
	}
	if let Some(focus_win) = whisker {
		// Меню в фокусе: перевести захваты на его окно фокуса.
		*menu_focus = Some(focus_win);
		ungrab_digits(ctx);
		grab_digits_on(ctx, focus_win);
		let _ = grab_keyboard_on(ctx, focus_win);
	}
}

/// KeyPress из нашего пассивного захвата Win+цифра.
fn core_press(ctx: &RawContext, swallowed: &mut HashSet<Keycode>, kc: Keycode) -> Option<AppEvent> {
	if !is_hotkey(ctx.hotkeys, kc) {
		return None;
	}
	if super_is_down(ctx.hotkeys, ctx.mods) {
		return map_press(ctx.hotkeys, kc);
	}
	// Захват сработал, хотя по физическим данным Win не зажат: на сервере
	// «залип» какой-то модификатор. Освобождаем его и пропускаем цифру
	// в приложение (пользователь хотел печатать, а не кликать).
	// Автоповтор уже пересланной цифры не пересылаем.
	if !swallowed.insert(kc) {
		return None;
	}
	resync_modifiers(ctx);
	forward_key(ctx, kc);
	None
}

/// Переслать цифру приложению как обычное нажатие.
fn forward_key(ctx: &RawContext, kc: Keycode) {
	// Снимаем активный захват, иначе синтетические события вернутся к нам.
	let _ = ctx.conn.ungrab_keyboard(CURRENT_TIME);
	// Физическое нажатие цифры «съедено» захватом, но на сервере цифра всё
	// ещё зажата — повторное нажатие той же клавиши сервер молча игнорирует.
	// Поэтому сначала отпускаем её и только потом нажимаем заново.
	fake_key(ctx.conn, ctx.mods, ctx.root, KEY_RELEASE_EVENT, kc);
	fake_key(ctx.conn, ctx.mods, ctx.root, KEY_PRESS_EVENT, kc);
	// Отпускание закроется само: физическое событие придёт приложению
	// напрямую (захват снят), а raw-обработчик добавит синтетическое.
}

/// Отпустить модификаторы, зажатые на сервере, но не физически.
/// Серверу отправляются только отпускания — залепить клавишу здесь нельзя.
fn resync_modifiers(ctx: &RawContext) {
	let reply = match ctx.conn.query_keymap().ok().and_then(|c| c.reply().ok()) {
		Some(reply) => reply,
		None => return,
	};
	let held: Vec<Keycode> = ctx.mods.lock().unwrap().held.iter().copied().collect();
	let stuck: Vec<Keycode> = ctx
		.hotkeys
		.modifier_keys
		.iter()
		.copied()
		.chain(ctx.hotkeys.super_keys.iter().copied())
		.filter(|kc| !held.contains(kc) && is_down(&reply.keys, *kc))
		.collect();
	for kc in stuck {
		fake_key(ctx.conn, ctx.mods, ctx.root, KEY_RELEASE_EVENT, kc);
	}
}

/// Зажата ли клавиша по ответу QueryKeymap (32 байта, бит на клавишу).
fn is_down(keys: &[u8; 32], kc: Keycode) -> bool {
	keys[(kc >> 3) as usize] & (1 << (kc & 7)) != 0
}

fn map_press(hotkeys: &Hotkeys, kc: Keycode) -> Option<AppEvent> {
	if let Some(&button) = hotkeys.buttons.get(&kc) {
		Some(AppEvent::KeyPress(button))
	} else if hotkeys.scroll_key == Some(kc) {
		Some(AppEvent::ScrollPress)
	} else {
		None
	}
}

fn map_release(hotkeys: &Hotkeys, kc: Keycode) -> Option<AppEvent> {
	if let Some(&button) = hotkeys.buttons.get(&kc) {
		Some(AppEvent::KeyRelease(button))
	} else if hotkeys.scroll_key == Some(kc) {
		Some(AppEvent::ScrollRelease)
	} else {
		None
	}
}
