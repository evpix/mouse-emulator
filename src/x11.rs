//! Подключение к X-серверу и глобальный перехват Win+1/2/3/4
//! (XGrabKey + XI2 raw-события как обход активных grab'ов меню).

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, Keycode, ModMask, Window};
use x11rb::protocol::{xinput, xkb, xtest};
use x11rb::rust_connection::RustConnection;

use crate::mouse::Button;

// Keysym'ы (значения из X11/keysymdef.h).
const XK_1: u32 = 0x0031;
const XK_2: u32 = 0x0032;
const XK_3: u32 = 0x0033;
const XK_4: u32 = 0x0034;
const XK_SUPER_L: u32 = 0xffeb;
const XK_SUPER_R: u32 = 0xffec;
const XK_NUM_LOCK: u32 = 0xff7f;

/// XkbUseCoreKbd — «основная клавиатура» для XKB-запросов.
const USE_CORE_KBD: u16 = 0x0100;

pub struct XContext {
	pub conn: Arc<RustConnection>,
	pub root: Window,
	grabs: Vec<(Keycode, ModMask)>,
}

/// Данные для распознавания хоткеев в главном цикле.
pub struct Hotkeys {
	pub buttons: HashMap<Keycode, Button>,
	pub super_keys: Vec<Keycode>,
	pub scroll_key: Option<Keycode>,
	/// KeyCode'ы «нажимаемых» (моментарных) модификаторов: Shift, Ctrl,
	/// Alt, Super, Hyper… Их надо временно отпускать на время эмуляции
	/// клика, чтобы клик не ушёл приложениям как «клик с модификатором».
	pub modifier_keys: Vec<Keycode>,
	/// Id «Virtual core XTEST keyboard» — устройства, через которое X-сервер
	/// проводит весь синтетический ввод (XTestFakeInput), в том числе наш.
	/// Raw-события клавиатуры мы получаем со всех устройств, и эхо наших
	/// собственных нажатий надо отличать от настоящих клавиш.
	pub xtest_keyboard: Option<u16>,
	/// KeyCode'ы всех хоткеев-цифр (1/2/3/4) — для динамического захвата.
	pub digit_codes: Vec<Keycode>,
	/// Варианты Lock/NumLock без Super — для захвата «голых» цифр.
	pub lock_variants: Vec<ModMask>,
}

impl XContext {
	/// Подключение, проверка расширений, захват хоткеев.
	pub fn init() -> Result<(Self, Hotkeys), Box<dyn Error>> {
		let (conn, screen) = x11rb::connect(None)?;
		let root = conn.setup().roots[screen].root;
		let conn = Arc::new(conn);

		// XTest обязателен: без него нельзя эмулировать мышь.
		xtest::get_version(&*conn, 2, 2)?
			.reply()
			.map_err(|_| "расширение XTest недоступно (нужен обычный X.org)")?;

		enable_detectable_autorepeat(&conn)?;

		let mut keys = Vec::new();
		for (keysym, button) in [
			(XK_1, Button::Left),
			(XK_2, Button::Middle),
			(XK_3, Button::Right),
		] {
			let keycode = keycode_of(&conn, keysym)?.ok_or_else(|| {
				format!("клавиша {} не найдена в текущей раскладке", button.code())
			})?;
			keys.push((keycode, button));
		}

		let mut super_keys = Vec::new();
		for ks in [XK_SUPER_L, XK_SUPER_R] {
			if let Some(kc) = keycode_of(&conn, ks)? {
				super_keys.push(kc);
			}
		}

		let super_mask = modifier_mask(&conn, &[XK_SUPER_L, XK_SUPER_R])?.unwrap_or(ModMask::M4);
		let num_lock = modifier_mask(&conn, &[XK_NUM_LOCK])?.unwrap_or(ModMask::M2);
		let modifier_keys = momentary_modifier_keycodes(&conn)?;

		// Хоткей должен работать при любом состоянии CapsLock/NumLock.
		let variants = [
			ModMask::default(),
			ModMask::LOCK,
			num_lock,
			ModMask::LOCK | num_lock,
		];

		let scroll_key = keycode_of(&conn, XK_4)?;
		if scroll_key.is_none() {
			eprintln!("Клавиша 4 не найдена в текущей раскладке — режим прокрутки недоступен.");
		}

		let digit_codes: Vec<Keycode> = keys.iter().map(|&(kc, _)| kc).chain(scroll_key).collect();
		let lock_variants = variants.to_vec();
		let mut grabs = Vec::new();
		let mut keymap = HashMap::new();
		for &(keycode, button) in &keys {
			keymap.insert(keycode, button);
		}
		let grab_codes = keys.iter().map(|&(kc, _)| kc).chain(scroll_key);
		for keycode in grab_codes {
			for extra in variants {
				let modifiers = super_mask | extra;
				let cookie = conn.grab_key(
					false,
					root,
					modifiers,
					keycode,
					GrabMode::ASYNC,
					GrabMode::ASYNC,
				)?;
				match cookie.check() {
					Ok(()) => grabs.push((keycode, modifiers)),
					Err(e) => eprintln!(
						"Не удалось захватить клавишу {keycode} ({e}). \
                         Возможно, сочетание занято окружением рабочего стола."
					),
				}
			}
		}

		let xtest_keyboard = find_xtest_keyboard(&conn);
		select_raw_keys(&conn, root)?;
		conn.flush()?;
		Ok((
			Self { conn, root, grabs },
			Hotkeys {
				buttons: keymap,
				super_keys,
				scroll_key,
				modifier_keys,
				xtest_keyboard,
				digit_codes,
				lock_variants,
			},
		))
	}

	/// Снять захваты при выходе.
	pub fn ungrab_all(&self) {
		for &(keycode, modifiers) in &self.grabs {
			let _ = self.conn.ungrab_key(keycode, self.root, modifiers);
		}
		let _ = self.conn.flush();
	}
}

/// XI2 raw-события клавиатуры: приходят даже при активном grab'е
/// (классическое GtkMenu), когда пассивный XGrabKey не активируется.
///
/// Raw-события выбираются на XIAllDevices, а не на XIAllMasterDevices:
/// копия события физического (подчинённого) устройства приходит всегда,
/// а копия мастер-устройства не доходит до нас, пока действует наш
/// собственный захват Win+цифра. Раньше из-за этого терялось отпускание Win.
fn select_raw_keys(conn: &RustConnection, root: Window) -> Result<(), Box<dyn Error>> {
	let ver = xinput::xi_query_version(conn, 2, 1)?.reply()?;
	if (ver.major_version, ver.minor_version) < (2, 1) {
		return Err("нужен XInput 2.1+".into());
	}
	const XI_ALL_DEVICES: u16 = 0;
	let mask = xinput::EventMask {
		deviceid: XI_ALL_DEVICES,
		mask: vec![xinput::XIEventMask::RAW_KEY_PRESS | xinput::XIEventMask::RAW_KEY_RELEASE],
	};
	xinput::xi_select_events(conn, root, &[mask])?.check()?;
	Ok(())
}

/// Id «Virtual core XTEST keyboard» (None, если устройства нет).
fn find_xtest_keyboard(conn: &RustConnection) -> Option<u16> {
	const XI_ALL_DEVICES: u16 = 0;
	let reply = xinput::xi_query_device(conn, XI_ALL_DEVICES)
		.ok()?
		.reply()
		.ok()?;
	reply
		.infos
		.iter()
		.find(|d| {
			d.type_ == xinput::DeviceType::SLAVE_KEYBOARD
				&& d.name.windows(5).any(|w| w == b"XTEST")
		})
		.map(|d| d.deviceid)
}

/// Первый keycode, у которого данный keysym стоит в первой группе раскладки.
fn keycode_of(conn: &RustConnection, keysym: u32) -> Result<Option<Keycode>, Box<dyn Error>> {
	let setup = conn.setup();
	let first = setup.min_keycode;
	let count = setup.max_keycode - first + 1;
	let reply = conn.get_keyboard_mapping(first, count)?.reply()?;
	let per = (reply.keysyms_per_keycode as usize).max(1);
	for (i, syms) in reply.keysyms.chunks(per).enumerate() {
		if syms.first() == Some(&keysym) {
			return Ok(Some(first + i as Keycode));
		}
	}
	Ok(None)
}

/// Бит модификатора (Mod1..Mod5), к которому привязаны данные keysym'ы.
fn modifier_mask(
	conn: &RustConnection,
	keysyms: &[u32],
) -> Result<Option<ModMask>, Box<dyn Error>> {
	let mut wanted = Vec::new();
	for &ks in keysyms {
		if let Some(kc) = keycode_of(conn, ks)? {
			wanted.push(kc);
		}
	}
	if wanted.is_empty() {
		return Ok(None);
	}
	let reply = conn.get_modifier_mapping()?.reply()?;
	let per = (reply.keycodes_per_modifier() as usize).max(1);
	for (slot, chunk) in reply.keycodes.chunks(per).enumerate() {
		if chunk.iter().any(|kc| wanted.contains(kc)) {
			return Ok(Some(ModMask::from(1u16 << slot)));
		}
	}
	Ok(None)
}

/// KeyCode'ы всех «нажимаемых» (моментарных) модификаторов из карты
/// модификаторов: Shift, Control, Mod1 (Alt), Mod3, Mod4 (Super), Mod5.
/// Слоты 1 (Lock/CapsLock) и 4 (Mod2/NumLock) пропускаем: их фейковое
/// нажатие-отпускание переключает состояние блокировки.
fn momentary_modifier_keycodes(conn: &RustConnection) -> Result<Vec<Keycode>, Box<dyn Error>> {
	let reply = conn.get_modifier_mapping()?.reply()?;
	let per = (reply.keycodes_per_modifier() as usize).max(1);
	let mut keys = Vec::new();
	for (slot, chunk) in reply.keycodes.chunks(per).enumerate() {
		if slot == 1 || slot == 4 {
			continue;
		}
		for &kc in chunk {
			if kc != 0 && !keys.contains(&kc) {
				keys.push(kc);
			}
		}
	}
	Ok(keys)
}

/// Просим сервер слать только KeyPress при автоповторе (без ложных KeyRelease),
/// иначе удержание Win+N выглядело бы как частые клики.
fn enable_detectable_autorepeat(conn: &RustConnection) -> Result<(), Box<dyn Error>> {
	let ext = xkb::use_extension(conn, 1, 0)?.reply()?;
	if !ext.supported {
		return Err("расширение XKB недоступно".into());
	}
	let flag = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
	let reply = xkb::per_client_flags(
		conn,
		USE_CORE_KBD,
		flag,
		flag,
		xkb::BoolCtrl::default(),
		xkb::BoolCtrl::default(),
		xkb::BoolCtrl::default(),
	)?
	.reply()?;
	if (reply.value.bits() & flag.bits()) == 0 {
		return Err("сервер не поддерживает detectable auto-repeat".into());
	}
	Ok(())
}
