//! Проверка «есть ли в окне прокрутка» через accessibility-шину (AT-SPI):
//! приложения сами рассказывают о своих областях прокрутки — scroll pane,
//! scrollbar, viewport, terminal, document web…
//!
//! Шина — опциональный источник: если она недоступна, окно в ней не
//! нашлось или обход дерева не уложился в лимит, ответ — None («неизвестно»),
//! и Win+4 не блокируется: ложный запрет хуже ложного разрешения.

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use zbus::blocking::connection::Builder as ConnectionBuilder;
use zbus::blocking::Connection;
use zbus::zvariant::export::serde;
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue};

/// Данные окна, по которым ищем его в accessibility-шине.
pub struct WinInfo {
	/// Заголовок окна: совпадает с именем корневого accessible.
	pub title: String,
	/// WM_CLASS (имя и класс программы) — чтобы искать в первую
	/// очередь среди окон того же приложения.
	pub classes: Vec<String>,
}

/// Сколько главный цикл готов ждать ответа accessibility-шины.
const QUERY_TIMEOUT: Duration = Duration::from_millis(1200);

/// Лимиты обхода дерева доступности: нажатие Win+4 не должно зависать
/// на приложениях с огромными деревьями (браузеры, офисные пакеты).
const MAX_NODES: u32 = 1200;
const MAX_DEPTH: u8 = 12;

/// Дерево доступности начинаем с реестра.
const REGISTRY: &str = "org.a11y.atspi.Registry";
const DESKTOP_PATH: &str = "/org/a11y/atspi/accessible/0";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// Номера ролей AT-SPI, дающих прокрутку: «со скролбаром» — scroll bar,
/// scroll pane, viewport; «просто прокрутка окна» — terminal, canvas,
/// html container, text и document-* (браузеры, просмотрщики, терминалы).
/// Числа — ATSPI_ROLE_* из atspi-constants.h.
const SCROLLABLE_ROLES: [u32; 13] = [
	6, 25, 48, 49, 60, 61, 68, 82, 92, 93, 94, 95, 96,
];
/// Роли корневых окон: alert, dialog, frame, window.
const TOPLEVEL_ROLES: [u32; 4] = [2, 16, 23, 69];

/// Ссылка на доступный объект: шина, на которой он живёт, + путь.
struct Ref {
	name: String,
	path: OwnedObjectPath,
}

/// Остаток лимитов обхода.
struct Budget {
	nodes: u32,
	deadline: Instant,
}

/// Один вызов метода AT-SPI: None — ошибка вызова или разбора ответа.
fn call<B, T>(
	conn: &Connection,
	ref_: &Ref,
	iface: &str,
	method: &str,
	body: &B,
) -> Option<T>
where
	B: serde::ser::Serialize + DynamicType,
	T: for<'de> serde::de::Deserialize<'de> + zbus::zvariant::Type,
{
	conn.call_method(Some(ref_.name.as_str()), ref_.path.as_str(), Some(iface), method, body)
		.ok()
		.and_then(|reply| reply.body().deserialize::<T>().ok())
}

/// Дети объекта: имена их шин приходят в самих ссылках (so).
fn children_of(conn: &Connection, ref_: &Ref) -> Option<Vec<Ref>> {
	let children = call::<_, Vec<(String, OwnedObjectPath)>>(conn, ref_, ACCESSIBLE, "GetChildren", &())?;
	Some(
		children
			.into_iter()
			.map(|(name, path)| Ref { name, path })
			.collect(),
	)
}

/// Имя объекта: сперва свойство Name (современный протокол),
/// затем старый метод GetName.
fn name_of(conn: &Connection, ref_: &Ref) -> Option<String> {
	if let Some(value) = call::<_, OwnedValue>(conn, ref_, PROPERTIES, "Get", &(ACCESSIBLE, "Name")) {
		if let Ok(name) = String::try_from(value) {
			return Some(name);
		}
	}
	call::<_, String>(conn, ref_, ACCESSIBLE, "GetName", &())
}

/// Роль объекта: номер (GetRole) или, на старых реализациях, строка
/// (GetRoleName). Незнакомое имя — не ошибка, это роль 0 («unknown»).
fn role_of(conn: &Connection, ref_: &Ref) -> Option<u32> {
	if let Some(role) = call::<_, u32>(conn, ref_, ACCESSIBLE, "GetRole", &()) {
		return Some(role);
	}
	let name = call::<_, String>(conn, ref_, ACCESSIBLE, "GetRoleName", &())?;
	Some(role_by_name(&name).unwrap_or(0))
}

/// Номер роли по её имени (нужен только для старых реализаций).
fn role_by_name(name: &str) -> Option<u32> {
	Some(match name {
		"canvas" => 6,
		"html container" => 25,
		"scroll bar" => 48,
		"scroll pane" => 49,
		"terminal" => 60,
		"text" => 61,
		"viewport" => 68,
		"document frame" => 82,
		"document spreadsheet" => 92,
		"document presentation" => 93,
		"document text" => 94,
		"document web" => 95,
		"document email" => 96,
		"alert" => 2,
		"dialog" => 16,
		"frame" => 23,
		"window" => 69,
		_ => return None,
	})
}

/// Приложение с этим именем похоже на WM_CLASS нашего окна?
fn app_matches(info: &WinInfo, app_name: &str) -> bool {
	let app_name = app_name.to_lowercase();
	info.classes.iter().any(|class| {
		let class = class.to_lowercase();
		app_name.contains(&class) || class.contains(&app_name)
	})
}

/// Обход поддерева: Some(true) — нашли роль с прокруткой; Some(false) —
/// обошли всё, прокрутки нет; None — упёрлись в лимит или ошибку.
fn subtree_scrollable(
	conn: &Connection,
	node: &Ref,
	depth: u8,
	budget: &mut Budget,
) -> Option<bool> {
	let role = role_of(conn, node)?;
	if SCROLLABLE_ROLES.contains(&role) {
		return Some(true);
	}
	if depth == 0 || budget.nodes == 0 || Instant::now() > budget.deadline {
		return None;
	}
	let children = children_of(conn, node)?;
	for child in children {
		if budget.nodes == 0 || Instant::now() > budget.deadline {
			return None;
		}
		budget.nodes -= 1;
		match subtree_scrollable(conn, &child, depth - 1, budget) {
			Some(true) => return Some(true),
			Some(false) => {} // дочернее обошли полностью, прокрутки нет — идём дальше
			None => return None, // обход не закончен — утверждать «нет прокрутки» нельзя
		}
	}
	Some(false)
}

/// Найти в шине окно с заголовком из WinInfo (листается по детям
/// приложений верхнего уровня; окно того же приложения — в приоритете).
fn find_frame(conn: &Connection, apps: Vec<Ref>, info: &WinInfo) -> Option<Ref> {
	let (mut first, mut rest): (Vec<Ref>, Vec<Ref>) = (Vec::new(), Vec::new());
	for app in apps {
		let app_name = name_of(conn, &app).unwrap_or_default();
		if app_matches(info, &app_name) {
			first.push(app);
		} else {
			rest.push(app);
		}
	}
	first.append(&mut rest);
	for app in first {
		let children = children_of(conn, &app)?;
		for child in children {
			if name_of(conn, &child).as_deref() != Some(info.title.as_str()) {
				continue;
			}
			let role = role_of(conn, &child)?;
			if TOPLEVEL_ROLES.contains(&role) {
				return Some(child);
			}
		}
	}
	None // окна в шине не нашли — есть ли в нём прокрутка, неизвестно
}

/// Окно прокручивается? Some(false) — уверенно нет: нашли окно и обошли
/// всё его дерево доступности, не встретив ролей с прокруткой.
fn query(conn: &Connection, info: &WinInfo) -> Option<bool> {
	let desktop = Ref {
		name: REGISTRY.into(),
		path: DESKTOP_PATH.try_into().ok()?,
	};
	let apps = children_of(conn, &desktop)?;
	let frame = find_frame(conn, apps, info)?;
	let mut budget = Budget {
		nodes: MAX_NODES,
		deadline: Instant::now() + QUERY_TIMEOUT,
	};
	subtree_scrollable(conn, &frame, MAX_DEPTH, &mut budget)
}

/// Подключение к accessibility-шине: адрес спрашиваем у служебной
/// org.a11y.Bus на сессионной шине — так же подключается libatspi.
fn connect() -> Option<Connection> {
	let session = Connection::session().ok()?;
	let reply = session
		.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.a11y.Bus"), "GetAddress", &())
		.ok()?;
	let address: String = reply.body().deserialize().ok()?;
	ConnectionBuilder::address(address.as_str()).ok()?.build().ok()
}

/// Клиент accessibility-шины. Запросы выполняются в отдельном потоке:
/// зависшее приложение не блокирует главный цикл — тот ждёт ответа
/// QUERY_TIMEOUT и при тишине пересоздаёт поток.
#[derive(Default)]
pub struct A11y {
	chan: Option<(Sender<WinInfo>, Receiver<Option<bool>>)>,
}

impl A11y {
	/// Есть ли в окне прокрутка? None — проверить не удалось.
	pub fn scrollable(&mut self, info: WinInfo) -> Option<bool> {
		if self.chan.is_none() {
			self.spawn();
		}
		let Some((tx, rx)) = &self.chan else {
			return None;
		};
		if tx.send(info).is_err() {
			self.chan = None;
			return None;
		}
		match rx.recv_timeout(QUERY_TIMEOUT) {
			Ok(verdict) => verdict,
			Err(_) => {
				// Поток молчит — забываем его, следующий запрос создаст нового.
				self.chan = None;
				None
			}
		}
	}

	fn spawn(&mut self) {
		let (ask_tx, ask_rx) = mpsc::channel::<WinInfo>();
		let (answer_tx, answer_rx) = mpsc::channel::<Option<bool>>();
		thread::spawn(move || {
			let mut conn: Option<Connection> = None;
			while let Ok(info) = ask_rx.recv() {
				if conn.is_none() {
					conn = connect();
				}
				let verdict = conn.as_ref().and_then(|conn| query(conn, &info));
				if answer_tx.send(verdict).is_err() {
					return; // главный цикл ждать уже не будет
				}
			}
		});
		self.chan = Some((ask_tx, answer_rx));
	}
}
