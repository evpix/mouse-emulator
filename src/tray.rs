//! Иконка в системном трее (протокол StatusNotifierItem поверх D-Bus).

use std::sync::mpsc::Sender;
use std::sync::Mutex;

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::StandardItem;
use ksni::{MenuItem, ToolTip, Tray};

use crate::AppEvent;

pub struct AppTray {
	quit: Mutex<Sender<AppEvent>>,
	icon: Option<ksni::Icon>,
}

impl AppTray {
	pub fn launch(
		quit: Sender<AppEvent>,
		icon: Option<ksni::Icon>,
	) -> Result<Handle<Self>, ksni::Error> {
		Self {
			quit: Mutex::new(quit),
			icon,
		}
		.spawn()
	}
}

impl Tray for AppTray {
	// Клик по иконке открывает меню, а не шлёт Activate.
	const MENU_ON_ACTIVATE: bool = true;

	fn id(&self) -> String {
		env!("CARGO_PKG_NAME").into()
	}

	fn title(&self) -> String {
		"Mouse Emulator".into()
	}

	fn icon_name(&self) -> String {
		// Хост трея предпочитает IconName над IconPixmap: если имя задано
		// всегда, наш pixmap игнорируется, а "input-mouse" может не быть
		// в теме — иконка пустая. Имя — только запасной вариант без PNG.
		if self.icon.is_some() {
			String::new()
		} else {
			"input-mouse".into()
		}
	}

	fn icon_pixmap(&self) -> Vec<ksni::Icon> {
		self.icon.iter().cloned().collect()
	}

	fn tool_tip(&self) -> ToolTip {
		ToolTip {
			title: "Mouse Emulator".into(),
			description: "Win+1 — ЛКМ, Win+2 — ЦКМ, Win+3 — ПКМ, Win+4 — прокрутка".into(),
			..Default::default()
		}
	}

	fn menu(&self) -> Vec<MenuItem<Self>> {
		vec![StandardItem {
			label: "Выключить".into(),
			activate: Box::new(|tray: &mut Self| {
				if let Ok(quit) = tray.quit.lock() {
					let _ = quit.send(AppEvent::Quit);
				}
			}),
			..Default::default()
		}
		.into()]
	}
}
