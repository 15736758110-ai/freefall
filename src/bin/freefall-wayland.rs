//! Persistent devices scoped to the selected Wayland connection.
#[cfg(not(target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("freefall-wayland is only supported on Linux Wayland");
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    wayland::run()
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::{
        io::{self, BufRead, Seek, Write},
        os::fd::AsFd,
        time::Instant,
    };

    use anyhow::{Result, ensure};
    use serde::Deserialize;
    use wayland_client::{
        Connection, Dispatch, QueueHandle, delegate_noop,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{
            wl_pointer::{Axis, AxisSource, ButtonState},
            wl_registry,
            wl_seat::WlSeat,
        },
    };
    use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
        zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    };
    use wayland_protocols_wlr::virtual_pointer::v1::client::{
        zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    };

    // Keep Ctrl+Alt+Fn as function keys instead of requesting a console switch.
    const KEYMAP: &std::ffi::CStr = cr#"xkb_keymap {
    xkb_keycodes { include "evdev+aliases(qwerty)" };
    xkb_types { include "complete" };
    xkb_compatibility { include "complete" };
    xkb_symbols { include "pc+us+inet(evdev)+srvr_ctrl(no_srvr_keys)" };
};"#;

    struct State;
    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
        fn event(
            _: &mut State,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<State>,
        ) {
        }
    }
    delegate_noop!(State: ignore WlSeat);
    delegate_noop!(State: ignore ZwpVirtualKeyboardManagerV1);
    delegate_noop!(State: ignore ZwpVirtualKeyboardV1);
    delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
    delegate_noop!(State: ignore ZwlrVirtualPointerV1);

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum Input {
        Move {
            x: u32,
            y: u32,
            width: u32,
            height: u32,
        },
        Button {
            code: u32,
            down: bool,
        },
        Scroll {
            dx: i32,
            dy: i32,
        },
        Press {
            code: u32,
            mods: u32,
        },
        Key {
            code: u32,
            down: bool,
        },
        Modifiers {
            mods: u32,
        },
    }

    pub(super) fn run() -> Result<()> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let q = queue.handle();
        let seat: WlSeat = globals.bind(&q, 1..=7, ())?;
        let pointer_manager: ZwlrVirtualPointerManagerV1 = globals.bind(&q, 1..=2, ())?;
        let key_manager: ZwpVirtualKeyboardManagerV1 = globals.bind(&q, 1..=1, ())?;
        let pointer = pointer_manager.create_virtual_pointer(Some(&seat), &q, ());
        let keyboard = key_manager.create_virtual_keyboard(&seat, &q, ());
        let mut map = tempfile::tempfile()?;
        let source = KEYMAP.to_bytes_with_nul();
        map.write_all(source)?;
        map.rewind()?;
        keyboard.keymap(1, map.as_fd(), source.len() as u32);
        queue.roundtrip(&mut State)?;
        let epoch = Instant::now();
        let mut held = 0;
        println!("ready");
        for line in io::stdin().lock().lines() {
            let time = epoch.elapsed().as_millis() as u32;
            match serde_json::from_str(&line?)? {
                Input::Move {
                    x,
                    y,
                    width,
                    height,
                } => {
                    ensure!(x < width && y < height, "position outside output");
                    pointer.motion_absolute(time, x, y, width, height);
                }
                Input::Button { code, down } => {
                    ensure!((272..=274).contains(&code), "unsupported pointer button");
                    pointer.button(
                        time,
                        code,
                        if down {
                            ButtonState::Pressed
                        } else {
                            ButtonState::Released
                        },
                    );
                }
                Input::Scroll { dx, dy } => {
                    pointer.axis_source(AxisSource::Wheel);
                    for (axis, steps) in [(Axis::VerticalScroll, dy), (Axis::HorizontalScroll, dx)]
                    {
                        if steps != 0 {
                            pointer.axis_discrete(time, axis, f64::from(steps) * 15.0, steps);
                        }
                    }
                }
                Input::Press { code, mods } => {
                    keyboard.modifiers(held | mods, 0, 0, 0);
                    keyboard.key(time, code, 1);
                    keyboard.key(time, code, 0);
                    keyboard.modifiers(held, 0, 0, 0);
                }
                Input::Key { code, down } => keyboard.key(time, code, u32::from(down)),
                Input::Modifiers { mods } => {
                    held = mods;
                    keyboard.modifiers(held, 0, 0, 0);
                }
            }
            pointer.frame();
            queue.roundtrip(&mut State)?;
            println!("ok");
        }
        keyboard.modifiers(0, 0, 0, 0);
        keyboard.destroy();
        pointer.destroy();
        conn.flush()?;
        Ok(())
    }

    #[test]
    fn ctrl_alt_super_preserves_function_keys() {
        use xkbcommon::xkb;

        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let map = xkb::Keymap::new_from_string(
            &context,
            KEYMAP.to_str().unwrap().to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let mut state = xkb::State::new(&map);
        state.update_mask(4 | 8 | 64, 0, 0, 0, 0, 0);
        for (n, code) in (59..=68u32).chain([87, 88]).enumerate() {
            let sym = state.key_get_one_sym(xkb::Keycode::new(code + 8));
            assert_eq!(xkb::keysym_get_name(sym), format!("F{}", n + 1));
        }
    }
}
