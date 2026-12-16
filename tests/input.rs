#![cfg(unix)]
//! Exercise real subprocess dispatch without changing the test runner's environment.
#[path = "../src/backend/input_fixture.rs"]
mod input_fixture;

use input_fixture::{isolated_on, linux_options, wayland_packets, wayland_worker};
use std::{env, fs, process::Command, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use freefall::{
    backend::{Backend, Capture},
    options::{self, Options},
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
    isolated_on(test, "HYPRLAND_INSTANCE_SIGNATURE", fixture)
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
        device.reset().await?;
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
    let (session, events, mut peer) = session::pair(&opts, &trace, &desktop.capture);
    let driver = async {
        let event = |e: serde_json::Value| json!({"kind":"dc_recv","raw":e.to_string()});
        peer.incoming
            .send(event(json!({"type":"session.created"})))
            .await?;
        let Packet::Frame(_, delivered) = peer.outgoing.recv().await.unwrap() else {
            panic!()
        };
        delivered
            .transmit(async { Ok::<_, anyhow::Error>(()) })
            .await?;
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
                    delivered
                        .transmit(async { Ok::<_, anyhow::Error>(()) })
                        .await?;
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

#[test]
fn wayland_hold_requires_a_ready_worker() -> Result<()> {
    isolated_on("wayland_hold_requires_a_ready_worker", "SWAYSOCK", async {
        wayland_worker()?;
        let mut desktop = Backend::open(&linux_options()).await?;
        let hold = json!({"type":"computer.hold","key":"ctrl"});
        fs::write("fail-start", "")?;
        assert!(desktop.execute(&hold).await.is_err());
        assert!(desktop.modifiers().is_empty());
        fs::remove_file("fail-start")?;
        desktop.execute(&hold).await?;
        assert_eq!(desktop.modifiers(), ["ctrl"]);
        desktop.reset().await?;
        Ok(())
    })
}

#[test]
fn wayland_worker_exit_clears_acknowledged_modifiers_on_recovery() -> Result<()> {
    isolated_on(
        "wayland_worker_exit_clears_acknowledged_modifiers_on_recovery",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            fs::write("exit-after-ok", "")?;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.hold","key":"shift"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            fs::remove_file("exit-after-ok")?;
            desktop
                .execute(&json!({"type":"computer.scroll","delta_y":-80}))
                .await?;
            desktop.reset().await?;
            assert_eq!(
                fs::read_to_string("output")?,
                "--output DP-2\n--output DP-2\n"
            );
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"modifiers","mods":4}),
                    json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"scroll","dx":0,"dy":2}),
                ]
            );
            Ok(())
        },
    )
}

#[test]
fn wayland_failed_release_drops_worker_and_release_all_clears_state() -> Result<()> {
    isolated_on(
        "wayland_failed_release_drops_worker_and_release_all_clears_state",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            fs::write("reject", "")?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.release","key":"ctrl"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            assert!(
                desktop
                    .execute(&json!({"type":"computer.release"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            fs::remove_file("reject")?;
            desktop
                .execute(&json!({"type":"computer.press","key":"l"}))
                .await?;
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("output")?.lines().count(), 3);
            assert_eq!(
                wayland_packets()?.last(),
                Some(&json!({"op":"press","code":38,"mods":0}))
            );
            Ok(())
        },
    )
}

#[test]
fn niri_anchors_only_pointer_starts_and_scroll_at_the_stream_cursor() -> Result<()> {
    isolated_on(
        "niri_anchors_only_pointer_starts_and_scroll_at_the_stream_cursor",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            for cmd in [
                json!({"type":"computer.click"}),
                json!({"type":"computer.drag"}),
                json!({"type":"computer.release","button":"left"}),
                json!({"type":"computer.hold","button":"left"}),
                json!({"type":"computer.scroll","y":-80}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await?;
            let anchor = json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"Flipped180"});
            let down = json!({"op":"button","code":272,"down":true});
            let up = json!({"op":"button","code":272,"down":false});
            let scroll = json!({"op":"scroll","dx":0,"dy":2});
            assert_eq!(
                wayland_packets()?,
                [
                    &anchor, &down, &up, &anchor, &down, &up, &anchor, &down, &anchor, &scroll, &up
                ]
                .map(Clone::clone)
            );
            assert_eq!(fs::read_to_string("stopped")?, "eof\n");
            Ok(())
        },
    )
}

#[test]
fn cancelled_wayland_requests_close_stdin_before_reuse_or_reset() -> Result<()> {
    isolated_on(
        "cancelled_wayland_requests_close_stdin_before_reuse_or_reset",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            let ctrl = json!({"type":"computer.hold","key":"ctrl"});
            let left = json!({"type":"computer.hold","button":"left"});
            let press = json!({"type":"computer.press","key":"l"});

            fs::write("block-ready", "")?;
            cancel_blocked(&mut desktop, &ctrl).await?;
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("stopped")?, "eof\n");
            fs::remove_file("block-ready")?;

            for reset in [false, true] {
                desktop.execute(&ctrl).await?;
                desktop.execute(&left).await?;
                fs::write("block-input", "")?;
                cancel_blocked(&mut desktop, &press).await?;
                fs::remove_file("block-input")?;
                if !reset {
                    fs::write("command-error", "")?;
                    desktop.execute(&press).await?;
                    fs::remove_file("command-error")?;
                }
                desktop.reset().await?;
                assert!(desktop.modifiers().is_empty());
            }
            assert_eq!(fs::read_to_string("stopped")?, "eof\neof\neof\neof\n");
            assert_eq!(fs::read_to_string("output")?.lines().count(), 4);
            let held = json!({"op":"modifiers","mods":4});
            let down = json!({"op":"button","down":true,"code":272});
            let chord = json!({"op":"press","code":38,"mods":4});
            let plain = json!({"op":"press","code":38,"mods":0});
            assert_eq!(
                wayland_packets()?,
                [&held, &down, &chord, &plain, &held, &down, &chord].map(Clone::clone)
            );
            Ok(())
        },
    )
}

async fn cancel_blocked(desktop: &mut Backend, cmd: &serde_json::Value) -> Result<()> {
    tokio::select! {
        result = desktop.execute(cmd) => anyhow::bail!("request finished before cancellation: {result:?}"),
        () = async {
            while !std::path::Path::new("blocked").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => Ok(fs::remove_file("blocked")?),
    }
}

#[test]
fn cancelled_button_without_ack_can_still_latch_unconfirmed() -> Result<()> {
    isolated_on(
        "cancelled_button_without_ack_can_still_latch_unconfirmed",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            fs::write("block-input", "")?;
            let down = json!({"type":"computer.hold","button":"left"});
            cancel_blocked(&mut desktop, &down).await?;
            fs::write("fail-stop", "")?;
            let reason = "Wayland input release was not confirmed";
            assert_eq!(desktop.reset().await.unwrap_err().to_string(), reason);
            assert_eq!(
                desktop.execute(&down).await.unwrap_err().to_string(),
                reason
            );
            assert_eq!(wayland_packets()?.len(), 1);
            Ok(())
        },
    )
}

#[test]
fn unconfirmed_sway_release_reports_held_modifiers_before_session_exit() -> Result<()> {
    isolated_on(
        "unconfirmed_sway_release_reports_held_modifiers_before_session_exit",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let opts = linux_options();
            let mut desktop = Backend::open(&opts).await?;
            desktop.capture = Backend::open(&Options::parse_from(["freefall"]))
                .await?
                .capture;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            fs::write("reject", "")?;
            fs::write("fail-stop", "")?;
            let trace = Trace::default();
            let (session, events, mut peer) = session::pair(&opts, &trace, &desktop.capture);
            let driver = async {
                let event = |e: serde_json::Value| json!({"kind":"dc_recv","raw":e.to_string()});
                peer.incoming
                    .send(event(json!({"type":"session.created"})))
                    .await?;
                let Packet::Frame(_, delivery) = peer.outgoing.recv().await.unwrap() else {
                    panic!()
                };
                delivery
                    .transmit(async { Ok::<_, anyhow::Error>(()) })
                    .await?;
                peer.incoming
                    .send(event(json!({"type":"computer.commands","updates":[{
                        "op":"ready","command_id":"release","command":{"type":"computer.release"}
                    }]})))
                    .await?;
                let mut results = Vec::new();
                while let Some(packet) = peer.outgoing.recv().await {
                    if let Packet::Json(message) = packet {
                        results.push(message["event"].clone());
                    }
                }
                Ok::<_, anyhow::Error>(results)
            };
            let (result, replies) = timeout(Duration::from_secs(5), async {
                tokio::join!(session.run(&mut desktop, events), driver)
            })
            .await?;
            assert_eq!(
                result.unwrap_err().to_string(),
                "Wayland input release was not confirmed"
            );
            let replies = replies?;
            assert_eq!(replies.len(), 1);
            assert_eq!(replies[0]["type"], "computer.command.results");
            assert_eq!(replies[0]["held_modifiers"], json!(["ctrl"]));
            assert_eq!(replies[0]["results"][0]["status"], "failed");
            Ok(())
        },
    )
}

#[test]
fn niri_context_describes_launcher_without_workspace_hotkeys() -> Result<()> {
    isolated_on(
        "niri_context_describes_launcher_without_workspace_hotkeys",
        "NIRI_SOCKET",
        async {
            fs::write("focus", r#"{"name":"DP-1","logical":null}"#)?;
            let opts = linux_options();
            let desktop = Backend::open(&opts).await?;
            let session = desktop
                .screen
                .prepare_session(&opts, &desktop.capture)
                .await?;
            let context = session["context"].as_str().unwrap();
            for phrase in ["Ctrl", "hotkey spotlight"] {
                assert!(context.contains(phrase), "{context}");
            }
            assert!(!context.contains("Super"));
            assert!(!context.contains("space_left") && !context.contains("space_right"));
            assert!(!context.contains("Displays:"));
            assert_eq!(
                fs::read_to_string("calls")?,
                "niri msg -j focused-output\nniri msg -j outputs\nniri msg -j outputs\n"
            );
            Ok(())
        },
    )
}

#[test]
fn niri_focus_errors_do_not_select_another_output() -> Result<()> {
    isolated_on(
        "niri_focus_errors_do_not_select_another_output",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            for (file, contents) in [
                ("focus", "{"),
                ("focus", "{}"),
                ("focus", r#"{"logical":null}"#),
                ("focus", r#"{"name":"","logical":null}"#),
                (
                    "focus",
                    r#"{"name":"DP-1","logical":[0,0,1920,1080,"Normal"]}"#,
                ),
                ("fail-focus", ""),
            ] {
                fs::write(file, contents)?;
                fs::write("calls", "")?;
                assert!(Backend::open(&linux_options()).await.is_err());
                assert_eq!(fs::read_to_string("calls")?, "niri msg -j focused-output\n");
                assert!(!std::path::Path::new("output").exists());
            }
            Ok(())
        },
    )
}

async fn verify_dp2_capture(capture: &Capture) -> Result<()> {
    image::RgbImage::new(1280, 720).save("screen.jpg")?;
    assert_eq!(capture.jpeg().await?, fs::read("screen.jpg")?);
    Ok(())
}

async fn assert_capture_stopped(capture: &Capture) -> Result<()> {
    assert_eq!(
        capture.jpeg().await.unwrap_err().to_string(),
        "Display unavailable"
    );
    let calls = fs::read_to_string("calls")?;
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("grim "))
            .collect::<Vec<_>>(),
        ["grim -c -t jpeg -q 75 -o DP-2 -s 0.5 -"]
    );
    Ok(())
}

#[test]
fn niri_action_waits_for_release_and_refuses_unconfirmed_shutdown() -> Result<()> {
    isolated_on(
        "niri_action_waits_for_release_and_refuses_unconfirmed_shutdown",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let opts = input_fixture::niri_action_options()?;
            fs::write(
                "focus",
                r#"{"name":"DP-2","logical":{"x":-2560,"y":0,"width":2560,"height":1440,"transform":"Flipped180"}}"#,
            )?;
            fs::write("require-eof", "")?;
            let action = json!({"type":"computer.text","text":"@ff next"});
            for fault in ["fail-stop", "signal", "stall", "command-error"] {
                fs::write("calls", "")?;
                let mut desktop = Backend::open(&opts).await?;
                verify_dp2_capture(&desktop.capture).await?;
                desktop.renderer = Backend::open(&Options::parse_from(["freefall"]))
                    .await?
                    .renderer;
                desktop
                    .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                    .await?;
                desktop
                    .execute(&json!({"type":"computer.hold","button":"left"}))
                    .await?;
                fs::write("stopped", "")?;
                fs::write(fault, "")?;
                let result = desktop.execute(&action).await;
                fs::remove_file(fault)?;
                if fault == "command-error" {
                    result?;
                    assert!(desktop.modifiers().is_empty());
                    assert!(fs::read_to_string("calls")?.contains("focus-monitor-next"));
                    desktop.reset().await?;
                } else {
                    let reason = "Wayland input release was not confirmed";
                    assert_eq!(result.unwrap_err().to_string(), reason);
                    assert_capture_stopped(&desktop.capture).await?;
                    assert_eq!(desktop.reset().await.unwrap_err().to_string(), reason);
                    for command in [&action, &json!({"type":"computer.press","key":"l"})] {
                        assert_eq!(
                            desktop.execute(command).await.unwrap_err().to_string(),
                            reason
                        );
                    }
                    assert_eq!(desktop.modifiers(), ["ctrl"]);
                    assert!(!fs::read_to_string("calls")?.contains("focus-monitor-next"));
                }
            }
            Ok(())
        },
    )
}

#[test]
fn niri_invalid_focus_or_failed_overlay_switch_stops_capture_and_input() -> Result<()> {
    isolated_on(
        "niri_invalid_focus_or_failed_overlay_switch_stops_capture_and_input",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let action = json!({
                "description":"Focus a monitor",
                "argv":["niri","msg","action","focus-monitor-next"]
            });
            fs::write(
                "config.json",
                json!({"actions":{"custom":action}}).to_string(),
            )?;
            let mut opts = linux_options();
            opts.session_config = Some("config.json".into());
            opts.load_session_config()?;
            for (focus, expected) in [
                ("null", "Missing Niri output name"),
                (
                    r#"{"name":"disabled","logical":null}"#,
                    "Focused Niri output is disabled",
                ),
                (
                    r#"{"name":"DP-3","logical":{"x":0,"y":0,"width":1920,"height":1080,"transform":"Normal"}}"#,
                    "Sandbox has no Wayland output",
                ),
            ] {
                fs::write("focus", "null")?;
                fs::write("stopped", "")?;
                fs::write("calls", "")?;
                let mut desktop = Backend::open(&opts).await?;
                let sandbox = Backend::open(&Options::parse_from(["freefall"])).await?;
                desktop.renderer = sandbox.renderer;
                let capture = desktop.capture.clone();
                verify_dp2_capture(&capture).await?;
                desktop
                    .execute(&json!({"type":"computer.hold","button":"left"}))
                    .await?;
                fs::write("focus", focus)?;
                let err = desktop
                    .execute(&json!({"type":"computer.text","text":"@ff custom"}))
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains(expected), "{err:#}");
                assert_eq!(fs::read_to_string("stopped")?, "eof\n");
                assert_capture_stopped(&capture).await?;
                let calls = fs::read_to_string("calls")?;
                assert!(
                    desktop
                        .execute(&json!({"type":"computer.text","text":"@ff custom"}))
                        .await
                        .is_err()
                );
                assert_eq!(fs::read_to_string("calls")?, calls);
                assert!(
                    desktop
                        .execute(&json!({"type":"computer.click"}))
                        .await
                        .is_err()
                );
            }
            Ok(())
        },
    )
}

#[test]
fn niri_capture_and_input_share_the_enabled_output() -> Result<()> {
    isolated_on(
        "niri_capture_and_input_share_the_enabled_output",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            verify_dp2_capture(&desktop.capture).await?;
            for cmd in [
                json!({"type":"computer.click","x":41,"y":67}),
                json!({"type":"computer.hold","key":"ctrl"}),
                json!({"type":"computer.scroll","delta_y":-80}),
                json!({"type":"computer.press","key":"l"}),
                json!({"type":"computer.release"}),
                json!({"type":"computer.text","text":"hello"}),
                json!({"type":"computer.inspect"}),
                json!({"type":"computer.hotkey","name":"space_left"}),
                json!({"type":"computer.hotkey","name":"space_right"}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
            let packets = wayland_packets()?;
            assert_eq!(
                packets,
                [
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"modifiers","mods":4}),
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"scroll","dx":0,"dy":2}),
                    json!({"op":"press","code":38,"mods":4}),
                    json!({"op":"modifiers","mods":0}),
                ]
            );
            assert_eq!(
                fs::read_to_string("calls")?,
                concat!(
                    "niri msg -j focused-output\n",
                    "niri msg -j outputs\n",
                    "grim -c -t jpeg -q 75 -o DP-2 -s 0.5 -\n",
                    "wtype -s 45 -- hello\n",
                    "niri msg -j focused-window\n",
                    "niri msg action focus-workspace-up\n",
                    "niri msg action focus-workspace-down\n",
                )
            );
            Ok(())
        },
    )
}

async fn move_after_failed_drag_motion() -> Result<()> {
    let mut desktop = Backend::open(&linux_options()).await?;
    desktop.execute(&json!({"type":"computer.drag"})).await?;
    let err = desktop
        .execute(&json!({"type":"computer.move","x":{"bogus":12}}))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "Invalid cursor coordinate");
    desktop
        .execute(&json!({"type":"computer.move","x":41,"y":67}))
        .await?;
    desktop.reset().await
}

#[test]
fn sway_failed_move_releases_drag_before_next_move() -> Result<()> {
    isolated_on(
        "sway_failed_move_releases_drag_before_next_move",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            move_after_failed_drag_motion().await?;
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Normal"}),
                ]
            );
            Ok(())
        },
    )
}

#[test]
fn hyprland_failed_move_releases_drag_before_next_move() -> Result<()> {
    isolated(
        "hyprland_failed_move_releases_drag_before_next_move",
        async {
            move_after_failed_drag_motion().await?;
            assert!(fs::read_to_string("calls")?.ends_with(concat!(
                "ydotool click 0x40\n",
                "ydotool click 0x80\n",
                "hyprctl dispatch hl.dsp.cursor.move({x=82,y=134})\n",
            )));
            Ok(())
        },
    )
}

#[test]
fn hyprland_failed_scroll_releases_drag_before_next_move() -> Result<()> {
    isolated(
        "hyprland_failed_scroll_releases_drag_before_next_move",
        async {
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop.execute(&json!({"type":"computer.drag"})).await?;
            fs::write("fail-scroll", "")?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.scroll","delta_y":-80}))
                    .await
                    .is_err()
            );
            desktop
                .execute(&json!({"type":"computer.move","x":41,"y":67}))
                .await?;
            assert!(fs::read_to_string("calls")?.ends_with(concat!(
                "ydotool click 0x40\n",
                "ydotool mousemove -w -- 0 -2\n",
                "ydotool click 0x80\n",
                "hyprctl dispatch hl.dsp.cursor.move({x=82,y=134})\n",
            )));
            desktop.reset().await
        },
    )
}

#[test]
fn hyprland_release_all_clears_modifiers_even_if_button_up_fails() -> Result<()> {
    isolated(
        "hyprland_release_all_clears_modifiers_even_if_button_up_fails",
        async {
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hold","button":"left"}))
                .await?;
            assert_eq!(desktop.modifiers(), ["ctrl"]);
            fs::write("fail-up", "")?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.release"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            desktop
                .execute(&json!({"type":"computer.press","key":"w"}))
                .await?;
            assert!(fs::read_to_string("calls")?.ends_with("wtype -s 45 -- w\n"));
            fs::remove_file("fail-up")?;
            desktop.reset().await
        },
    )
}

#[test]
fn failed_super_shortcut_releases_ydotool_holds() -> Result<()> {
    isolated("failed_super_shortcut_releases_ydotool_holds", async {
        let mut desktop = Backend::open(&linux_options()).await?;
        desktop
            .execute(&json!({"type":"computer.hold","button":"left"}))
            .await?;
        desktop
            .execute(&json!({"type":"computer.hold","key":"super"}))
            .await?;
        wayland_worker()?;
        fs::write("reject", "")?;
        assert!(
            desktop
                .execute(&json!({"type":"computer.press","key":"l"}))
                .await
                .is_err()
        );
        assert_eq!(desktop.modifiers(), ["super"]);
        desktop.reset().await?;
        assert!(desktop.modifiers().is_empty());
        assert!(
            fs::read_to_string("calls")?
                .ends_with("ydotool click 0x40\nfreefall-wayland\nydotool click 0x80\n")
        );
        Ok(())
    })
}

#[test]
fn hyprland_without_ydotoold() -> Result<()> {
    isolated("hyprland_without_ydotoold", async {
        wayland_worker()?;
        // The fixture sets YDOTOOL_SOCKET to a nonexistent path.
        fs::write("ydotool", "#!/bin/sh\necho ydotool >> calls\nexit 2\n")?;
        let opts = linux_options();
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
        desktop.reset().await?;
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
        wayland_worker()?;
        fs::remove_file("ydotool")?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        desktop
            .execute(&json!({"type":"computer.click","button":"middle"}))
            .await?;
        desktop.reset().await?;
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
        let opts = linux_options();
        let click = json!({"type":"computer.click"});
        wayland_worker()?;
        fs::write(
            "freefall-wayland",
            "#!/bin/sh\necho unavailable >> calls\nexit 1\n",
        )?;
        let mut desktop = Backend::open(&opts).await?;
        desktop.execute(&click).await?;
        desktop
            .execute(&json!({"type":"computer.hold","character":"w"}))
            .await?;
        desktop.reset().await?;
        assert_eq!(
            fs::read_to_string("calls")?,
            "hyprctl monitors -j\nunavailable\nydotool click 0x40\nydotool click 0x80\nydotool key 17:1\nydotool key 17:0\n"
        );

        // Once a press may have reached the compositor, never replay it via ydotool.
        fs::write("calls", "")?;
        wayland_worker()?;
        fs::write("lose_ack", "")?;
        // Reset allows a fresh handshake, even after using the fallback.
        assert!(desktop.execute(&click).await.is_err());
        fs::remove_file("freefall-wayland")?;
        assert!(desktop.execute(&click).await.is_err());
        desktop.reset().await?;
        fs::remove_file("lose_ack")?;
        desktop.reset().await?;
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
        let opts = linux_options();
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
        wayland_worker()?;
        let opts = linux_options();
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
        desktop.reset().await?;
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
        wayland_worker()?;
        let opts = linux_options();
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
        desktop.reset().await?;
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
            wayland_worker()?;
            let opts = linux_options();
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
            desktop.reset().await?;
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
            let opts = linux_options();
            let mut desktop = Backend::open(&opts).await?;
            let hold = json!({"type":"computer.hold","character":"w"});
            assert!(desktop.execute(&hold).await.is_err());
            assert!(desktop.execute(&hold).await.is_err());
            desktop.reset().await?;
            wayland_worker()?;
            fs::write(
                "freefall-wayland",
                "#!/bin/sh\necho ready\nread -r packet\nexit 1\n",
            )?;
            assert!(desktop.execute(&hold).await.is_err());
            desktop.reset().await?;
            wayland_worker()?;
            desktop.execute(&hold).await?;
            desktop.reset().await?;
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
        wayland_worker()?;
        let opts = linux_options();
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
        desktop.reset().await?;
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
    let mut desktop = Backend::open(&linux_options()).await?;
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
    desktop.reset().await?;
    let calls = fs::read_to_string("calls")?;
    assert!(calls.contains("dms ipc call launcher open\ndms ipc call island status"));
    assert!(calls.contains("ydotool key 29:1 38:1 38:0 29:0"));
    assert!(calls.contains("wtype -s 45 -- echo hi\nydotool key 28:1 28:0\nydotool key 15:1 15:0"));
    assert!(calls.ends_with("ydotool click 0x40\nwtype -s 45 -- first\nydotool click 0x80\n"));
    Ok(())
}
