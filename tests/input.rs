#![cfg(unix)]
//! Exercise real subprocess dispatch without changing the test runner's environment.
use std::{env, fs, os::unix::fs::PermissionsExt, process::Command, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use freefall::{
    backend::Backend,
    options::{Options, executable},
    protocol::Trace,
    session::{self, Packet},
};
use serde_json::json;
use tokio::time::timeout;

#[test]
fn missing_display_fails_before_auth_or_signaling() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let trace = dir.path().join("trace.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_freefall"))
        .args(["--mode", "linux", "--no-overlay", "--trace"])
        .arg(&trace)
        .env_clear()
        .env("HOME", dir.path())
        .output()?;
    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr)?;
    assert!(message.contains("Wayland display required"), "{message}");
    assert!(fs::read_to_string(trace)?.is_empty());
    Ok(())
}

fn isolated(test: &str, fixture: impl Future<Output = Result<()>>) -> Result<()> {
    if env::var_os("FREEFALL_INPUT_FIXTURE").is_some() {
        assert_eq!(env::var("FREEFALL_INPUT_FIXTURE")?, env::var("PATH")?);
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(fixture);
    }
    let dir = tempfile::tempdir()?;
    for name in ["hyprctl", "dms", "wtype", "ydotool", "adb"] {
        let exe = dir.path().join(name);
        fs::write(
            &exe,
            r#"#!/bin/sh
echo "${0##*/} $*" >> calls
case "$*" in
    'exec-out screencap -p') exec "$CAT" screen.png ;;
    'monitors -j') echo '[{"focused":true,"name":"DP-1","width":3440,"height":1440}]' ;;
    '-j binds') echo '[{"key":"T","modmask":72,"description":"Toggle scratchpad","arg":"private"}]' ;;
    'dispatch hl.dsp.cursor.move({x=50,y=80})') exit 1 ;;
    'ipc call island status')
        if test -e empty; then echo '{"launcherInputFocused":true,"launcherResultCount":0}'
        else echo '{"launcherInputFocused":true,"launcherResultCount":1}'; fi ;;
    '-s 45 -- first') exec "$SLEEP" 5 ;;
esac
"#,
        )?;
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700))?;
    }
    let child = Command::new(env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .current_dir(dir.path())
        .env_clear()
        .env("FREEFALL_INPUT_FIXTURE", dir.path())
        .env("PATH", dir.path())
        .env("SLEEP", executable("sleep").context("missing sleep")?)
        .env("CAT", executable("cat").context("missing cat")?)
        .env("HYPRLAND_INSTANCE_SIGNATURE", "test")
        .env("YDOTOOL_SOCKET", dir.path().join("blocked"))
        .status()?;
    assert!(child.success());
    Ok(())
}

#[test]
fn android_capture_and_swipe() -> Result<()> {
    isolated("android_capture_and_swipe", async {
        let opts = Options::parse_from(["freefall", "--mode", "android"]);
        let mut device = Backend::open(&opts).await?;
        let tap = json!({"type":"computer.click","x":100,"y":200});
        assert!(device.execute(&tap).await.is_err());
        image::RgbaImage::from_pixel(270, 600, image::Rgba([200, 80, 5, 255]))
            .save("screen.png")?;
        let frame = image::load_from_memory(&device.capture.jpeg().await?)?.to_rgb8();
        assert_eq!(frame.dimensions(), (540, 1200));
        device.execute(&tap).await?;
        device
            .execute(&json!({"type":"computer.text","text":"screen timeout"}))
            .await?;
        device
            .execute(&json!({"type":"computer.press","key":"escape"}))
            .await?;
        let start = json!({"type":"computer.drag","button":"left"});
        let release = json!({"type":"computer.release"});
        device
            .execute(&json!({"type":"computer.move","x":460,"y":1010}))
            .await?;
        device.execute(&start).await?;
        for y in [850, 690, 530, 370] {
            device
                .execute(&json!({"type":"computer.move","y":{"absolute":y}}))
                .await?;
        }
        assert!(!fs::read_to_string("calls")?.contains("swipe"));
        device.execute(&release).await?;
        device.execute(&start).await?;
        device
            .execute(&json!({"type":"computer.move","x":150,"y":250}))
            .await?;
        device.reset().await;
        device.execute(&release).await?;
        device
            .execute(&json!({"type":"computer.scroll","delta_y":-240}))
            .await?;
        device
            .execute(&json!({
                "type":"computer.drag", "from":{"x":200,"y":400}, "to":{"x":80,"y":300}
            }))
            .await?;
        assert_eq!(
            fs::read_to_string("calls")?,
            concat!(
                "adb exec-out screencap -p\n",
                "adb shell input tap 50 100\n",
                "adb shell input text 'screen%stimeout'\n",
                "adb shell input keyevent 4\n",
                "adb shell input swipe 230 505 230 185 300\n",
                "adb shell input swipe 135 435 135 165 300\n",
                "adb shell input swipe 100 200 40 150 300\n"
            )
        );
        Ok(())
    })
}

#[test]
fn preview_reads_shortcuts_by_default_and_respects_opt_out() -> Result<()> {
    isolated(
        "preview_reads_shortcuts_by_default_and_respects_opt_out",
        async {
            let print_context = |args: &[&str]| -> Result<String> {
                let output = Command::new(env!("CARGO_BIN_EXE_freefall"))
                    .args([
                        "--mode",
                        "linux",
                        "--no-overlay",
                        "--print-context",
                        "--trace",
                        "trace",
                    ])
                    .args(args)
                    .output()?;
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(!std::path::Path::new("trace").exists());
                Ok(String::from_utf8(output.stdout)?)
            };
            assert!(!print_context(&["--no-hyprland-bindings"])?.contains("Toggle scratchpad"));
            assert!(!fs::read_to_string("calls")?.contains("binds"));
            let preview = print_context(&[])?;
            assert!(preview.contains("cmd+option+t = Toggle scratchpad"));
            assert!(!preview.contains("private"));
            assert!(fs::read_to_string("calls")?.ends_with("hyprctl -j binds\n"));
            Ok(())
        },
    )
}

#[test]
fn only_exact_ready_actions_run_once_without_typing_or_faking_user_messages() -> Result<()> {
    isolated(
        "only_exact_ready_actions_run_once_without_typing_or_faking_user_messages",
        local_actions(),
    )
}

async fn local_actions() -> Result<()> {
    fs::write("config.json", json!({"actions":{
        "blue":{"description":"Visit the blue room","argv":["hyprctl","dispatch","fixed argument"]}
    }}).to_string())?;
    let mut opts = Options::parse_from([
        "freefall",
        "--mode",
        "linux",
        "--no-overlay",
        "--session-config",
        "config.json",
    ]);
    opts.load_session_config()?;
    let action = json!({"type":"computer.text","text":"@ff blue"});
    let mut desktop = Backend::open(&opts).await?;
    assert!(desktop.execute(&action).await.is_err());
    assert!(!fs::read_to_string("calls")?.contains("dispatch"));

    let sandbox = Backend::open(&Options::parse_from(["freefall", "--interactive"])).await?;
    desktop.renderer = sandbox.renderer;
    desktop.capture = sandbox.capture;
    desktop.screen = sandbox.screen;
    let clean = desktop.capture.jpeg().await?;
    let trace = Trace::default();
    let (session, events, mut peer) = session::pair(&opts, &trace);
    let driver = async {
        let event = |e: serde_json::Value| json!({"kind":"dc_recv","raw":e.to_string()});
        peer.incoming
            .send(event(json!({"type":"session.created"})))
            .await?;
        let Packet::Frame(_, delivered) = peer.outgoing.recv().await.unwrap() else {
            panic!()
        };
        delivered.send_replace(Some(std::time::Instant::now()));
        let ready = json!({"op":"ready","command_id":"ok","command":action});
        peer.incoming.send(event(json!({"type":"computer.commands","updates":[
            {"op":"begin","command_id":"partial","command":action},
            {"op":"ready","command_id":"plain","command":{"type":"computer.text","text":"hello @ff blue"}},
            {"op":"ready","command_id":"bad","command":{"type":"computer.text","text":"@ff blue; more"}},
            {"op":"ready","command_id":"extra","command":{"type":"computer.text","text":"@ff blue\n"}},
            ready, ready
        ]}))).await?;
        loop {
            match peer.outgoing.recv().await.context("Missing results")? {
                Packet::Frame(_, delivered) => {
                    delivered.send_replace(Some(std::time::Instant::now()));
                }
                Packet::Json(packet) => {
                    assert_eq!(packet["event"]["type"], "computer.command.results");
                    let results = packet["event"]["results"].as_array().unwrap();
                    assert_eq!(
                        results
                            .iter()
                            .map(|r| r["status"].as_str().unwrap())
                            .collect::<Vec<_>>(),
                        ["succeeded", "failed", "failed", "succeeded"]
                    );
                    break;
                }
            }
        }
        peer.incoming.send(json!({"kind":"dc_closed"})).await?;
        Ok::<(), anyhow::Error>(())
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(session.run(&mut desktop, events), driver)
    })
    .await??;
    assert!(desktop.capture.jpeg().await? != clean);
    desktop
        .execute(&json!({"type":"annotations.clear"}))
        .await?;
    assert!(desktop.capture.jpeg().await? == clean);
    let calls = fs::read_to_string("calls")?;
    let dispatched: Vec<_> = calls.lines().filter(|l| !l.contains("monitors")).collect();
    assert_eq!(
        dispatched,
        [
            "wtype -s 45 -- hello @ff blue",
            "hyprctl dispatch fixed argument"
        ]
    );
    Ok(())
}

fn wayland_stub() -> Result<()> {
    fs::write(
        "freefall-wayland",
        r#"#!/bin/sh
echo freefall-wayland >> calls
echo ready
while IFS= read -r packet; do
    echo "$packet" >> packets
    if test -e lose_ack; then exit 1; fi
    echo ok
done
"#,
    )?;
    fs::set_permissions("freefall-wayland", fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn wayland_packets() -> Result<Vec<serde_json::Value>> {
    Ok(fs::read_to_string("packets")?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?)
}

#[test]
fn hyprland_without_ydotoold() -> Result<()> {
    isolated("hyprland_without_ydotoold", async {
        wayland_stub()?;
        // The fixture sets YDOTOOL_SOCKET to a nonexistent path.
        fs::write("ydotool", "#!/bin/sh\necho ydotool >> calls\nexit 2\n")?;
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--no-overlay"]);
        let mut desktop = Backend::open(&opts).await?;
        for cmd in [
            json!({"type":"computer.click","x":20,"y":30}),
            json!({"type":"computer.hold","key":"shift"}),
            json!({"type":"computer.click","button":"right"}),
            json!({"type":"computer.release"}),
            json!({"type":"computer.scroll","dy":-40}),
            json!({"type":"computer.hotkey","keys":["ctrl","l"]}),
            json!({"type":"computer.drag","button":"left"}),
        ] {
            desktop.execute(&cmd).await?;
        }
        // A cancelled drag must release its button on the same device.
        desktop.reset().await;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
                json!({"op":"modifiers","mods":1}),
                json!({"op":"button","code":273,"down":true}),
                json!({"op":"button","code":273,"down":false}),
                json!({"op":"modifiers","mods":0}),
                json!({"op":"scroll","dx":0,"dy":1}),
                json!({"op":"press","code":38,"mods":4}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
            ]
        );
        let calls = fs::read_to_string("calls")?;
        assert!(
            calls.contains("freefall-wayland\nhyprctl dispatch hl.dsp.cursor.move({x=40,y=60})")
        );
        assert!(!calls.contains("ydotool"));
        Ok(())
    })
}

#[test]
fn hyprland_without_ydotool_binary() -> Result<()> {
    isolated("hyprland_without_ydotool_binary", async {
        wayland_stub()?;
        fs::remove_file("ydotool")?;
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--no-overlay"]);
        let mut desktop = Backend::open(&opts).await?;
        desktop
            .execute(&json!({"type":"computer.click","button":"middle"}))
            .await?;
        desktop.reset().await;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"button","code":274,"down":true}),
                json!({"op":"button","code":274,"down":false}),
            ]
        );
        Ok(())
    })
}

#[test]
fn hyprland_falls_back_only_before_input() -> Result<()> {
    isolated("hyprland_falls_back_only_before_input", async {
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--no-overlay"]);
        let click = json!({"type":"computer.click"});
        wayland_stub()?;
        fs::write(
            "freefall-wayland",
            "#!/bin/sh\necho unavailable >> calls\nexit 1\n",
        )?;
        let mut desktop = Backend::open(&opts).await?;
        desktop.execute(&click).await?;
        desktop
            .execute(&json!({"type":"computer.hold","character":"w"}))
            .await?;
        desktop.reset().await;
        assert_eq!(
            fs::read_to_string("calls")?,
            "hyprctl monitors -j\nunavailable\nydotool click 0x40\nydotool click 0x80\nydotool key 17:1\nydotool key 17:0\n"
        );

        // Once a press may have reached the compositor, never replay it via ydotool.
        fs::write("calls", "")?;
        wayland_stub()?;
        fs::write("lose_ack", "")?;
        // Reset allows a fresh handshake, even after using the fallback.
        assert!(desktop.execute(&click).await.is_err());
        desktop.reset().await;
        fs::remove_file("lose_ack")?;
        desktop.reset().await;
        assert_eq!(
            wayland_packets()?,
            [json!({"op":"button","code":272,"down":true})]
        );
        assert!(!fs::read_to_string("calls")?.contains("ydotool"));
        Ok(())
    })
}

#[test]
fn hyprland_reports_missing_input_backends() -> Result<()> {
    isolated("hyprland_reports_missing_input_backends", async {
        fs::remove_file("ydotool")?;
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--no-overlay"]);
        let mut desktop = Backend::open(&opts).await?;
        let err = desktop
            .execute(&json!({"type":"computer.click"}))
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("freefall-wayland") && message.contains("ydotoold"),
            "{err:#}"
        );
        Ok(())
    })
}

#[test]
fn hyprland_holds_character_until_release() -> Result<()> {
    isolated("hyprland_holds_character_until_release", async {
        wayland_stub()?;
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--no-overlay"]);
        let mut desktop = Backend::open(&opts).await?;
        let hold = json!({"type":"computer.hold","character":"w"});
        desktop.execute(&hold).await?;
        desktop.execute(&hold).await?;
        desktop
            .execute(&json!({"type":"computer.sleep","ms":1}))
            .await?;
        assert!(desktop.modifiers().is_empty());
        assert_eq!(
            wayland_packets()?,
            [json!({"op":"key","code":17,"down":true})]
        );
        desktop
            .execute(&json!({"type":"computer.release","character":"w"}))
            .await?;
        desktop.reset().await;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":17,"down":false}),
            ]
        );
        Ok(())
    })
}

#[test]
fn hyprland_cleans_up_held_keys() -> Result<()> {
    isolated("hyprland_cleans_up_held_keys", async {
        wayland_stub()?;
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--no-overlay"]);
        let mut desktop = Backend::open(&opts).await?;
        let hold = json!({"type":"computer.hold","key":"W"});
        desktop.execute(&hold).await?;
        desktop
            .execute(&json!({"type":"computer.hold","character":"d"}))
            .await?;
        desktop
            .execute(&json!({"type":"computer.release","character":"w"}))
            .await?;
        desktop.execute(&json!({"type":"computer.release"})).await?;
        desktop.execute(&hold).await?;
        assert!(
            desktop
                .execute(&json!({"type":"computer.hold","key":"invalid"}))
                .await
                .is_err()
        );
        desktop.execute(&hold).await?;
        desktop.reset().await;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":32,"down":true}),
                json!({"op":"key","code":17,"down":false}),
                json!({"op":"key","code":32,"down":false}),
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":17,"down":false}),
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":17,"down":false}),
            ]
        );
        Ok(())
    })
}

#[test]
fn hyprland_holds_arrows_separately_from_mouse_buttons() -> Result<()> {
    isolated(
        "hyprland_holds_arrows_separately_from_mouse_buttons",
        async {
            wayland_stub()?;
            let opts = Options::parse_from(["freefall", "--mode", "linux", "--no-overlay"]);
            let mut desktop = Backend::open(&opts).await?;
            for cmd in [
                json!({"type":"computer.hold","key":"left"}),
                json!({"type":"computer.hold","key":"","character":"w"}),
                json!({"type":"computer.release","key":"","character":"w"}),
                json!({"type":"computer.hold","button":"left"}),
                json!({"type":"computer.release","button":"left"}),
                json!({"type":"computer.release","key":"left"}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await;
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"key","code":105,"down":true}),
                    json!({"op":"key","code":17,"down":true}),
                    json!({"op":"key","code":17,"down":false}),
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"key","code":105,"down":false}),
                ]
            );
            assert!(!fs::read_to_string("calls")?.contains("ydotool"));
            Ok(())
        },
    )
}

#[test]
fn hyprland_retries_failed_holds_after_worker_recovery() -> Result<()> {
    isolated(
        "hyprland_retries_failed_holds_after_worker_recovery",
        async {
            fs::remove_file("ydotool")?;
            let opts = Options::parse_from(["freefall", "--mode", "linux", "--no-overlay"]);
            let mut desktop = Backend::open(&opts).await?;
            let hold = json!({"type":"computer.hold","character":"w"});
            assert!(desktop.execute(&hold).await.is_err());
            assert!(desktop.execute(&hold).await.is_err());
            desktop.reset().await;
            wayland_stub()?;
            fs::write(
                "freefall-wayland",
                "#!/bin/sh\necho ready\nread -r packet\nexit 1\n",
            )?;
            assert!(desktop.execute(&hold).await.is_err());
            desktop.reset().await;
            wayland_stub()?;
            desktop.execute(&hold).await?;
            desktop.reset().await;
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"key","code":17,"down":true}),
                    json!({"op":"key","code":17,"down":false}),
                ]
            );
            Ok(())
        },
    )
}

#[test]
fn hyprland_super_shortcuts_use_physical_keys() -> Result<()> {
    isolated("hyprland_super_shortcuts_use_physical_keys", async {
        wayland_stub()?;
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--no-overlay"]);
        let mut desktop = Backend::open(&opts).await?;
        for cmd in [
            json!({"type":"computer.hold","key":"cmd"}),
            json!({"type":"computer.press","character":"3"}),
            json!({"type":"computer.release","key":"command"}),
            json!({"type":"computer.hotkey","keys":["super","shift","enter"]}),
            json!({"type":"computer.hotkey","keys":["cmd","option","t"]}),
            json!({"type":"computer.hotkey","keys":["cmd","ctrl","option","f12"]}),
            json!({"type":"computer.hotkey","keys":["ctrl","alt","f1"]}),
        ] {
            desktop.execute(&cmd).await?;
        }
        assert!(desktop.modifiers().is_empty());
        desktop.reset().await;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"modifiers","mods":64}),
                json!({"op":"press","mods":64,"code":4}),
                json!({"op":"modifiers","mods":0}),
                json!({"op":"press","mods":65,"code":28}),
                json!({"op":"press","mods":72,"code":20}),
                json!({"op":"press","mods":76,"code":88}),
                json!({"op":"press","mods":12,"code":59}),
            ]
        );
        assert_eq!(
            fs::read_to_string("calls")?,
            "hyprctl monitors -j\nfreefall-wayland\n"
        );
        Ok(())
    })
}

#[test]
fn hyprland_input_and_cancellation() -> Result<()> {
    isolated("hyprland_input_and_cancellation", hyprland())
}

async fn hyprland() -> Result<()> {
    let opts = Options::parse_from(["freefall", "--mode", "linux", "--no-overlay"]);
    let mut desktop = Backend::open(&opts).await?;
    for (x, y) in [(550, 330), (25, 40), (50, 90)] {
        desktop
            .execute(&json!({"type":"computer.move","x":{"absolute":x},"y":{"absolute":y}}))
            .await?;
    }
    let calls = fs::read_to_string("calls")?;
    assert!(calls.contains("dispatch hl.dsp.cursor.move({x=1100,y=660})"));
    assert!(
        calls.ends_with("hyprctl dispatch movecursor 50 80\nhyprctl dispatch movecursor 100 180\n")
    );

    desktop
        .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
        .await?;
    desktop
        .execute(&json!({"type":"computer.text","text":"Mousepad"}))
        .await?;
    fs::write("empty", "")?;
    let enter = json!({"type":"computer.press","key":"enter"});
    assert!(desktop.execute(&enter).await.is_err());
    assert!(!fs::read_to_string("calls")?.contains("ydotool"));
    fs::remove_file("empty")?;
    desktop.execute(&enter).await?;
    desktop
        .execute(&json!({"type":"computer.hold","key":"ctrl"}))
        .await?;
    assert_eq!(desktop.modifiers(), ["ctrl"]);
    desktop
        .execute(&json!({"type":"computer.press","character":"l"}))
        .await?;
    desktop.execute(&json!({"type":"computer.release"})).await?;
    assert!(desktop.modifiers().is_empty());

    desktop
        .execute(&json!({"type":"computer.text","text":"echo hi\r\n\t"}))
        .await?;
    desktop
        .execute(&json!({"type":"computer.drag","button":"left"}))
        .await?;
    let paste = json!({"type":"computer.text","text":"first\nsecond"});
    assert!(
        timeout(Duration::from_millis(250), desktop.execute(&paste))
            .await
            .is_err()
    );
    desktop.reset().await;
    let calls = fs::read_to_string("calls")?;
    assert!(calls.contains("dms ipc call launcher open\ndms ipc call island status"));
    assert!(calls.contains("ydotool key 29:1 38:1 38:0 29:0"));
    assert!(calls.contains("wtype -s 45 -- echo hi\nydotool key 28:1 28:0\nydotool key 15:1 15:0"));
    assert!(calls.ends_with("ydotool click 0x40\nwtype -s 45 -- first\nydotool click 0x80\n"));
    Ok(())
}
