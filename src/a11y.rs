//! Проверка «есть ли в окне прокрутка» через accessibility-шину (AT-SPI):
//! окна приложений GTK, Qt и других тулкитов сами рассказывают о своих
//! зонах прокрутки — скролбарах, областях прокрутки, деревьях, таблицах,
//! текстах, документах.
//!
//! «Прокрутки нет» утверждается только про маленькое полностью
//! прочитанное окно (кнопки да подписи) без единой роли, способной
//! прокручивать. Всё непрочитанное — шина молчит, дерево скудное,
//! обход оборвался по лимитам, окно в шине не нашлось — считается
//! «неизвестно», и включение НЕ запрещается: ложный запрет хуже
//! ложного разрешения.

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use zbus::blocking::connection::Builder as ConnectionBuilder;
use zbus::blocking::Connection;
use zbus::zvariant::export::serde;
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Value};

/// Данные окна, по которым ищем его в accessibility-шине.
pub struct WinInfo {
	/// Заголовок окна: совпадает с именем корневого accessible.
	pub title: String,
	/// WM_CLASS (имя и класс программы) — чтобы искать в первую
	/// очередь среди окон того же приложения.
	pub classes: Vec<String>,
}

/// Сколько главный цикл готов ждать ответа accessibility-шины
/// (сам обход дерева уложен в QUERY_BUDGET — чуть короче).
const RECV_TIMEOUT: Duration = Duration::from_millis(2000);
const QUERY_BUDGET: Duration = Duration::from_millis(1500);

/// Лимиты обхода дерева: нажатие Win+4 не должно зависать на
/// приложениях с огромными деревьями (браузеры, офисные пакеты).
const MAX_NODES: u32 = 1500;
const MAX_DEPTH: u8 = 14;

/// Честный запрет — только про полностью прочитанное маленькое окно:
/// меньше MIN_DENY_NODES — дерево скудное (мост приложения не заработал),
/// больше MAX_DENY_NODES — контент может быть просто не размечен.
const MIN_DENY_NODES: u32 = 6;
const MAX_DENY_NODES: u32 = 16;
/// …и в прочитанном окне видно хотя бы столько разных ролей.
const MIN_DENY_ROLES: usize = 2;

/// Реестр AT-SPI и путь «рабочего стола» — корня дерева окон.
/// Так же обращается libatspi (ATSPI_DBUS_PATH_ROOT): реестр
/// отдаёт по нему ссылки на корни зарегистрированных приложений.
const REGISTRY: &str = "org.a11y.atspi.Registry";
const DESKTOP_PATH: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// ATSPI_STATE_ACTIVE — активное окно приложения.
const STATE_ACTIVE: u32 = 1;

/// Роли, способные прокручивать (ATSPI_ROLE_* из atspi-constants.h):
/// canvas, drawing area, html container, image, list, list box, scroll bar,
/// scroll pane, table, terminal, text, tree, tree table, viewport, paragraph,
/// document frame и document spreadsheet/presentation/text/web/email —
/// то есть и «со скролбаром», и «просто прокручиваемый контент»
/// (терминалы, деревья, таблицы, браузеры, просмотрщики, формы в
/// областях прокрутки). Числа — ATSPI_ROLE_* из atspi-constants.h.
const SCROLLABLE_ROLES: [u32; 21] = [
	6, 18, 25, 27, 31, 48, 49, 55, 60, 61, 65, 66, 68, 73, 82, 92, 93, 94, 95, 96, 98,
];
/// Роли корневых окон: alert, dialog, frame, window.
const TOPLEVEL_ROLES: [u32; 4] = [2, 16, 23, 69];

/// Ссылка на доступный объект: шина, на которой он живёт, + путь.
struct Ref {
	name: String,
	path: OwnedObjectPath,
}

/// Счётчики обхода: узлы, разные роли и общий дедлайн.
struct Stats {
	nodes: u32,
	roles: Vec<u32>,
	deadline: Instant,
}

impl Stats {
	fn new(deadline: Instant) -> Self {
		Self {
			nodes: 0,
			roles: Vec::new(),
			deadline,
		}
	}

	fn visit(&mut self, role: u32) {
		self.nodes += 1;
		if !self.roles.contains(&role) {
			self.roles.push(role);
		}
	}

	fn exhausted(&self) -> bool {
		self.nodes >= MAX_NODES || Instant::now() > self.deadline
	}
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

/// Дети объекта: имена их шин приходят в самих ссылках (so). Пустое имя —
/// «объект живёт на той же шине, что и родитель», подставляем родительское
/// (так делают некоторые реализации, включая старые мосты Qt).
fn children_of(conn: &Connection, ref_: &Ref) -> Option<Vec<Ref>> {
	let children =
		call::<_, Vec<(String, OwnedObjectPath)>>(conn, ref_, ACCESSIBLE, "GetChildren", &())?;
	Some(
		children
			.into_iter()
			.map(|(name, path)| {
				let name = if name.is_empty() {
					ref_.name.clone()
				} else {
					name
				};
				Ref { name, path }
			})
			.collect(),
	)
}

/// Дети, не сумевшие ответить, — как отсутствие детей: приложение
/// пропускается, а не роняет весь поиск.
fn frames_of(conn: &Connection, app: &Ref) -> Vec<Ref> {
	children_of(conn, app).unwrap_or_default()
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

/// Состояния объекта (ATSPI_STATE_*).
fn states_of(conn: &Connection, ref_: &Ref) -> Option<Vec<u32>> {
	call::<_, Vec<u32>>(conn, ref_, ACCESSIBLE, "GetState", &())
}

/// Номер роли по её имени (нужен для реализаций без GetRole).
fn role_by_name(name: &str) -> Option<u32> {
	Some(match name {
		"canvas" => 6,
		"drawing area" => 18,
		"html container" => 25,
		"image" => 27,
		"list" => 31,
		"scroll bar" => 48,
		"scroll pane" => 49,
		"table" => 55,
		"terminal" => 60,
		"text" => 61,
		"tree" => 65,
		"tree table" => 66,
		"viewport" => 68,
		"paragraph" => 73,
		"document frame" => 82,
		"document spreadsheet" => 92,
		"document presentation" => 93,
		"document text" => 94,
		"document web" => 95,
		"document email" => 96,
		"list box" => 98,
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
	!app_name.is_empty()
		&& info.classes.iter().any(|class| {
			let class = class.to_lowercase();
			app_name.contains(&class) || class.contains(&app_name)
		})
}

/// Заголовки сравниваем нестрого: тулкиты иногда меняют регистр
/// или прибавляют пробелы.
fn name_eq(a: &str, b: &str) -> bool {
	a.trim().eq_ignore_ascii_case(b.trim())
}

/// Это корневое окно приложения, а не попап или диалог-внутрянка?
fn is_toplevel(conn: &Connection, ref_: &Ref) -> bool {
	role_of(conn, ref_)
		.map(|role| TOPLEVEL_ROLES.contains(&role))
		.unwrap_or(false)
}

/// Найти в шине окно из WinInfo. Три сигнала, по очереди:
/// 1. совпадение заголовка — у любого приложения;
/// 2. единственное окно «своего» приложения (совпал WM_CLASS);
/// 3. активное окно «своего» приложения — под курсором почти всегда оно.
fn find_frame(conn: &Connection, apps: &[Ref], info: &WinInfo, deadline: &Instant) -> Option<Ref> {
	let mut own = Vec::new();
	let mut rest = Vec::new();
	for app in apps {
		if Instant::now() > *deadline {
			return None;
		}
		let name = name_of(conn, app).unwrap_or_default();
		if app_matches(info, &name) {
			own.push(app);
		} else {
			rest.push(app);
		}
	}
	// 1. Заголовок.
	for app in own.iter().chain(rest.iter()) {
		if Instant::now() > *deadline {
			return None;
		}
		for frame in frames_of(conn, app) {
			let name = name_of(conn, &frame).unwrap_or_default();
			if name_eq(&name, &info.title) && is_toplevel(conn, &frame) {
				return Some(frame);
			}
		}
	}
	// 2. Единственное окно своего приложения.
	for app in &own {
		if Instant::now() > *deadline {
			return None;
		}
		let frames: Vec<Ref> = frames_of(conn, app)
			.into_iter()
			.filter(|frame| is_toplevel(conn, frame))
			.collect();
		if frames.len() == 1 {
			return frames.into_iter().next();
		}
	}
	// 3. Активное окно своего приложения.
	for app in &own {
		if Instant::now() > *deadline {
			return None;
		}
		for frame in frames_of(conn, app) {
			if !is_toplevel(conn, &frame) {
				continue;
			}
			if states_of(conn, &frame)
				.map(|states| states.contains(&STATE_ACTIVE))
				.unwrap_or(false)
			{
				return Some(frame);
			}
		}
	}
	None // окно не опознали — есть ли в нём прокрутка, неизвестно
}

/// Обход поддерева: Some(true) — нашли роль с прокруткой; Some(false) —
/// прочли всё до конца, прокручивающих ролей нет; None — не дочитали
/// (лимит, дедлайн или ошибка), утверждать что-либо нельзя.
fn walk(conn: &Connection, node: &Ref, depth: u8, stats: &mut Stats) -> Option<bool> {
	let role = role_of(conn, node)?;
	stats.visit(role);
	if SCROLLABLE_ROLES.contains(&role) {
		return Some(true);
	}
	if depth == 0 || stats.exhausted() {
		return None;
	}
	let children = children_of(conn, node)?;
	for child in &children {
		if stats.exhausted() {
			return None;
		}
		match walk(conn, child, depth - 1, stats) {
			Some(true) => return Some(true),
			Some(false) => {} // ветку прочли полностью — идём дальше
			None => return None, // ветка не дочитана — «нет прокрутки» утверждать нельзя
		}
	}
	Some(false)
}

/// Окно прокручивается? Some(false) — уверенно нет; None — неизвестно.
fn query(conn: &Connection, info: &WinInfo) -> Option<bool> {
	let deadline = Instant::now() + QUERY_BUDGET;
	let desktop = Ref {
		name: REGISTRY.into(),
		path: DESKTOP_PATH.try_into().ok()?,
	};
	let apps = children_of(conn, &desktop)?;
	let frame = find_frame(conn, &apps, info, &deadline)?;
	let mut stats = Stats::new(deadline);
	match walk(conn, &frame, MAX_DEPTH, &mut stats) {
		Some(true) => Some(true),
		None => None,
		Some(false) => {
			// Запрет честен только про маленькое полностью размеченное окно:
			// в крупном контент мог быть просто не размечен — не запрещаем.
			if stats.nodes >= MIN_DENY_NODES
				&& stats.nodes <= MAX_DENY_NODES
				&& stats.roles.len() >= MIN_DENY_ROLES
			{
				Some(false)
			} else {
				None
			}
		}
	}
}

/// Подключение к accessibility-шине: адрес спрашиваем у служебной
/// org.a11y.Bus на сессионной шине — так же подключается libatspi.
/// Заодно объявляем себя accessibility-клиентом (org.a11y.Status.IsEnabled):
/// после этого GTK/Qt подгружают свои мосты и появляются в шине —
/// так делают скринридеры (Orca).
fn connect() -> Option<Connection> {
	let session = Connection::session().ok()?;
	let _ = session.call_method(
		Some("org.a11y.Bus"),
		"/org/a11y/bus",
		Some(PROPERTIES),
		"Set",
		&("org.a11y.Status", "IsEnabled", Value::Bool(true)),
	);
	let reply = session
		.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.a11y.Bus"), "GetAddress", &())
		.ok()?;
	let address: String = reply.body().deserialize().ok()?;
	ConnectionBuilder::address(address.as_str()).ok()?.build().ok()
}

/// Клиент accessibility-шины. Запросы выполняются в отдельном потоке:
/// зависшее приложение не блокирует главный цикл — тот ждёт ответа
/// RECV_TIMEOUT и при тишине пересоздаёт поток.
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
		match rx.recv_timeout(RECV_TIMEOUT) {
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
