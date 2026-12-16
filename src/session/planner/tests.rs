use super::*;
use crate::{
    backend::Backend,
    protocol::Trace,
    session::{self, ControlCommand, Peer},
};
use axum::{Json, Router, routing::post};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use clap::Parser;
use serde_json::Value;
use tokio::{net::TcpListener, sync::mpsc};

type Review = (Value, oneshot::Sender<String>);

async fn fake_model(session: &mut Session<'_>) -> Result<mpsc::UnboundedReceiver<Review>> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    session
        .planner_client()
        .unwrap()
        .set(reqwest::Client::builder().no_proxy().build()?)
        .expect("Each connection starts with a fresh client slot");
    let planner = session.planner.as_mut().unwrap();
    planner.model.endpoint = Some(format!("http://{}/responses", listener.local_addr()?));
    // Ask for the next frame immediately after each response in these tests.
    planner.config.interval_seconds = 0;
    let (send, requests) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/responses",
        post(move |Json(request): Json<Value>| async move {
            let (answer, response) = oneshot::channel();
            let _ = send.send((request, answer));
            response.await.unwrap_or_default()
        }),
    );
    tokio::spawn(axum::serve(listener, app).into_future());
    Ok(requests)
}

fn response(action: &str, memory: &str, instruction: &str) -> String {
    let output = json!({"action":action,"memory":memory,"instruction":instruction});
    let message = json!({"type":"response.output_item.done","item":{
        "type":"message","role":"assistant","content":[{"type":"output_text","text":output.to_string()}]
    }});
    format!(
        "event: response.output_item.done\r\ndata: {message}\r\n\r\ndata: {{\"type\":\"response.completed\"}}\n\n"
    )
}

#[test]
fn only_complete_valid_guidance_can_reach_skydive() {
    let complete = response("steer", "First step", "Check the queue");
    let (partial, end) = complete.split_once("\r\n\r\n").unwrap();
    for stream in [
        partial.to_string(),
        end.to_string(),
        format!("{partial}\n\n{complete}"),
        complete.replace("output_text", "refusal"),
        response("steer", "", "   "),
        response("steer", "", "First\nSecond"),
        response("steer", "", "@ff test"),
        response("steer", "", &"a".repeat(481)),
        response("wait", "", "Unrequested advice"),
        response("done", &"a".repeat(1601), ""),
        response("click", "", "Direct action"),
    ] {
        assert!(codex::decode(stream.as_bytes()).is_err());
    }
}

async fn incoming(peer: &Peer, event: Value) -> Result<()> {
    peer.incoming
        .send(json!({"kind":"dc_recv","raw":event.to_string()}))
        .await
}

async fn next_event(peer: &mut Peer) -> Result<Value> {
    loop {
        match peer.outgoing.recv().await.context("Peer ended")? {
            Packet::Frame(_, delivery) => {
                delivery
                    .transmit(async { Ok::<_, anyhow::Error>(()) })
                    .await?
            }
            Packet::Json(packet) if packet["kind"] == "dc_send" => {
                return Ok(packet["event"].clone());
            }
            _ => {}
        }
    }
}

async fn next_review(
    peer: &mut Peer,
    requests: &mut mpsc::UnboundedReceiver<Review>,
) -> Result<Review> {
    loop {
        let packet = peer.outgoing.recv().await.context("Peer ended")?;
        let Packet::Frame(frame, delivery) = packet else {
            panic!("Unexpected message while waiting for a review")
        };
        let sampled = delivery.sample.is_some();
        assert!(requests.try_recv().is_err());
        delivery
            .transmit(async { Ok::<_, anyhow::Error>(()) })
            .await?;
        if sampled {
            let jpeg = frame.into_jpeg_bytes()?;
            let (body, reply) = requests.recv().await.context("Missing review")?;
            assert_eq!(body["store"], false);
            assert_eq!(body["tools"], json!([]));
            let content = &body["input"][0]["content"];
            assert_eq!(
                content[1]["image_url"],
                format!("data:image/jpeg;base64,{}", BASE64_STANDARD.encode(jpeg))
            );
            return Ok((
                serde_json::from_str(content[0]["text"].as_str().unwrap())?,
                reply,
            ));
        }
    }
}

#[tokio::test]
async fn planner_shares_delivered_frames_and_steers_without_blocking_commands() -> Result<()> {
    let opts = Options::parse_from([
        "freefall",
        "--planner",
        "--prompt",
        "Sort the queue",
        "--context",
        "Do not submit",
        "--planner-instructions",
        "High priority first",
    ]);
    let trace = Trace::default();
    let mut backend = Backend::open(&opts).await?;
    let (mut session, events, mut peer) = session::pair(&opts, &trace, &backend.capture);
    let mut requests = fake_model(&mut session).await?;
    let (observer, mut log) = mpsc::unbounded_channel();
    let session = session.with_observer(observer);
    let drive = async {
        let Packet::Frame(_, first) = peer.outgoing.recv().await.unwrap() else {
            panic!()
        };
        assert!(first.sample.is_none());
        first.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
        incoming(&peer, json!({"type":"session.created"})).await?;
        let (context, answer) = next_review(&mut peer, &mut requests).await?;
        assert_eq!(context["session_context"], "Do not submit");
        assert_eq!(context["strategy_notes"], "High priority first");
        assert_eq!(context["task"]["goal"], "Sort the queue");
        incoming(
            &peer,
            json!({"type":"computer.label.updated","title":"Sorting"}),
        )
        .await?;
        let typed = json!({"op":"ready","command_id":"a","command":{"type":"computer.text","text":"do not forward"}});
        incoming(&peer, json!({"type":"computer.commands","updates":[typed,typed,
            {"op":"ready","command_id":"b","command":{"type":"computer.ink","tool":"text1","text":"Next","points":[[10,10]]}},
            {"op":"ready","command_id":"c","command":{"type":"unsupported"}}
        ]})).await?;
        let ack = next_event(&mut peer).await?;
        assert_eq!(ack["type"], "computer.command.results");
        assert_eq!(ack["results"].as_array().unwrap().len(), 3);
        answer
            .send(response("steer", "Queue open", "Group by priority"))
            .unwrap();
        let event = next_event(&mut peer).await?;
        assert_eq!(event["type"], "input.text.append");
        assert_eq!(event["text"], "[Planner] Group by priority");
        assert!(event["event_id"].is_string() && event["submission_id"].is_string());

        let (context, answer) = next_review(&mut peer, &mut requests).await?;
        assert_eq!(context["task"]["memory"], "Queue open");
        assert_eq!(context["task"]["last_instruction"], "Group by priority");
        assert_eq!(
            context["task"]["progress"],
            json!({"succeeded":2,"failed":1,"label":"Sorting","reply":"Next"})
        );
        assert!(!context.to_string().contains("do not forward"));
        answer
            .send(response("steer", "Sorted", "Group by priority"))
            .unwrap();
        let (context, answer) = next_review(&mut peer, &mut requests).await?;
        assert_eq!(context["task"]["memory"], "Sorted");
        answer.send(response("wait", "Checking", "")).unwrap();
        let (context, answer) = next_review(&mut peer, &mut requests).await?;
        assert_eq!(context["task"]["memory"], "Checking");
        answer.send(response("done", "Complete", "")).unwrap();
        loop {
            if matches!(log.recv().await.unwrap(), SessionEvent::Log(msg) if msg.contains("Finished reviewing"))
            {
                break;
            }
        }
        let Packet::Frame(_, frame) = peer.outgoing.recv().await.unwrap() else {
            panic!()
        };
        assert!(frame.sample.is_none());
        peer.incoming.send(json!({"kind":"dc_closed"})).await
    };
    timeout(Duration::from_secs(10), async {
        tokio::try_join!(session.run(&mut backend, events), drive)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn manual_input_cancels_in_flight_guidance_and_planner_errors_are_local() -> Result<()> {
    let opts = Options::parse_from(["freefall", "--planner", "--bar"]);
    let trace = Trace::default();
    let mut backend = Backend::open(&opts).await?;
    let (mut session, events, mut peer) = session::pair(&opts, &trace, &backend.capture);
    let mut requests = fake_model(&mut session).await?;
    let (observer, mut log) = mpsc::unbounded_channel();
    let session = session.with_observer(observer);
    let (tx, control) = mpsc::channel(8);
    let submit = |text: &str| tx.send(ControlCommand::SubmitText(text.to_owned()));
    let drive = async {
        incoming(&peer, json!({"type":"session.created"})).await?;
        peer.ready.wait_for(|r| *r).await?;
        let Packet::Frame(_, first) = peer.outgoing.recv().await.unwrap() else {
            panic!()
        };
        assert!(first.sample.is_none());
        first.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
        submit("Inspect these rows").await?;
        assert_eq!(next_event(&mut peer).await?["text"], "Inspect these rows");
        let (_, pending) = next_review(&mut peer, &mut requests).await?;
        submit("Only use the first row").await?;
        assert_eq!(
            next_event(&mut peer).await?["text"],
            "Only use the first row"
        );
        let _ = pending.send(response("steer", "old", "Stale guidance"));
        let (context, pending) = next_review(&mut peer, &mut requests).await?;
        assert_eq!(
            context["task"]["updates"],
            json!(["Only use the first row"])
        );
        assert_eq!(context["task"]["memory"], "");
        submit("/planner pause").await?;
        submit("Direct request").await?;
        assert_eq!(next_event(&mut peer).await?["text"], "Direct request");
        let _ = pending.send(response("steer", "old", "Stale guidance"));
        submit("/planner resume").await?;
        submit("New goal").await?;
        assert_eq!(next_event(&mut peer).await?["text"], "New goal");
        let (context, answer) = next_review(&mut peer, &mut requests).await?;
        assert_eq!(context["task"]["goal"], "New goal");
        assert!(!context.to_string().contains("Direct request"));
        answer
            .send("data: {\"type\":\"response.failed\"}\n\n".into())
            .unwrap();
        loop {
            if matches!(log.recv().await.unwrap(), SessionEvent::Log(msg) if msg.contains("Review failed"))
            {
                break;
            }
        }
        submit("Still connected").await?;
        assert_eq!(next_event(&mut peer).await?["text"], "Still connected");
        let (_, pending) = next_review(&mut peer, &mut requests).await?;
        incoming(&peer, json!({"type":"computer.safety.started"})).await?;
        incoming(
            &peer,
            json!({"type":"computer.safety.finished","outcome":"blocked"}),
        )
        .await?;
        loop {
            if matches!(log.recv().await.unwrap(), SessionEvent::Status { text, .. } if text.starts_with("Blocked"))
            {
                break;
            }
        }
        let _ = pending.send(response("steer", "old", "Stale guidance"));
        submit("Another goal").await?;
        assert_eq!(next_event(&mut peer).await?["text"], "Another goal");
        let (context, _pending) = next_review(&mut peer, &mut requests).await?;
        assert_eq!(context["task"]["goal"], "Another goal");
        tx.send(ControlCommand::Disconnect).await?;
        Ok::<_, anyhow::Error>(())
    };
    timeout(Duration::from_secs(10), async {
        tokio::try_join!(
            session.run_with_control(&mut backend, events, Some(control)),
            drive
        )
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn a_lost_capture_discards_advice_without_waiving_the_interval() -> Result<()> {
    let opts = Options::parse_from(["freefall", "--planner", "--prompt", "Review the queue"]);
    let trace = Trace::default();
    let backend = Backend::open(&opts).await?;
    let (mut session, _events, mut peer) = session::pair(&opts, &trace, &backend.capture);
    let mut requests = fake_model(&mut session).await?;
    let planner = session.planner.as_mut().unwrap();
    planner.config.interval_seconds = 15;
    let planner = session.planner.as_ref().unwrap();
    let start = Instant::now();
    let mut next = start;
    let drive = async {
        let (_, answer) = next_review(&mut peer, &mut requests).await?;
        *session.freshness.delivered.lock().unwrap() = None;
        answer
            .send(response("steer", "stale", "Stale guidance"))
            .unwrap();
        Ok::<_, anyhow::Error>(())
    };
    timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = session.frames() => panic!("Frame loop ended early: {result:?}"),
            result = async { tokio::try_join!(planner.review(&session, &mut next), drive) } => result,
        }
    }).await??;
    assert!(next >= start + Duration::from_secs(15));
    assert!(
        planner
            .state
            .lock()
            .unwrap()
            .task
            .as_ref()
            .unwrap()
            .memory
            .is_empty()
    );
    while let Ok(packet) = peer.outgoing.try_recv() {
        assert!(matches!(packet, Packet::Frame(..)));
    }
    Ok(())
}
