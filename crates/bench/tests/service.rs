//! The service, as agents and other machines see it.
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use clap::Parser;
use kvm_bench::board::{Boards, Plugged};
use kvm_bench::desktop::{Computing, Desktop, HEIGHT, WIDTH};
use mcp_kvm::actions::{Action, Flash};
use mcp_kvm::capture::{self, Source};
use mcp_kvm::client;
use mcp_kvm::flash::Which;
use mcp_kvm::link::LinkSpec;
use mcp_kvm::machines::{Destination, Machines};
use mcp_kvm::operator::Operator;
use mcp_kvm::service::{self, Service};
use mcp_kvm::settings::Settings;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

#[derive(Parser)]
struct Options {
    #[command(flatten)]
    settings: Settings,
}

/// A machine that runs the service, with a KVM plugged into it or not.
struct Machine {
    address: SocketAddr,
    desktop: Desktop,
    _boards: Option<Plugged>,
    stop: oneshot::Sender<()>,
    running: JoinHandle<std::io::Result<()>>,
}

const ANY_PORT: &str = "127.0.0.1:0";

/// What is plugged into a machine.
#[derive(Clone, Copy, PartialEq)]
enum Has {
    Everything,
    BoardOnly,
    Nothing,
}

async fn machine(name: &str, address: &str, has_kvm: bool, peers: &[SocketAddr]) -> Machine {
    machine_with(name, address, if has_kvm { Has::Everything } else { Has::Nothing }, peers).await
}

async fn machine_with(name: &str, address: &str, has: Has, peers: &[SocketAddr]) -> Machine {
    let desktop = Desktop::new(Computing::default());
    let boards = (has != Has::Nothing).then(|| Boards::default().plug(desktop.clone()));
    let mut settings = Options::parse_from(["test", &format!("--capture-size={WIDTH}x{HEIGHT}")]).settings;
    let port = boards.as_ref().map_or("/nowhere/board".into(), |boards| boards.port.display().to_string());
    settings.link = LinkSpec::Serial(Some(port));
    let screen: Box<dyn Source> =
        if has == Has::Everything { Box::new(desktop.clone()) } else { capture::dongle("/nowhere/screen", 1920, 1080) };

    let listener = service::listen(address.parse().unwrap()).await.unwrap();
    let address = listener.local_addr().unwrap();
    let operator = Operator::with_source(&settings, screen);
    let machines = Machines::new(name.into(), operator.clone());
    let peers = peers.iter().enumerate();
    let peers =
        peers.map(|(i, at)| Destination { host: format!("alias-{i}"), port: at.port(), without_ssh: true }).collect();
    let (stop, stopped) = oneshot::channel();
    let service = Service { listener, operator, machines, peers };
    let running = tokio::spawn(service.run(async {
        stopped.await.ok();
    }));
    Machine { address, desktop, _boards: boards, stop, running }
}

impl Machine {
    async fn stop(self) {
        self.stop.send(()).unwrap();
        timeout(Duration::from_secs(8), self.running).await.expect("it stops in time").unwrap().unwrap();
    }
}

/// Sends a request as an MCP client does. Gives the status of the answer, and its body.
async fn post(address: SocketAddr, headers: &str, body: &Value) -> (u16, String) {
    let body = body.to_string();
    // HTTP 1.0, for an answer in one piece.
    let request = format!(
        "POST /mcp HTTP/1.0\r\nHost: {address}\r\nContent-Type: application/json\r\nAccept: application/json, \
         text/event-stream\r\nMcp-Protocol-Version: 2025-06-18\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let answer = String::from_utf8(answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    (head.split(' ').nth(1).unwrap().parse().unwrap(), body.to_owned())
}

async fn request(address: SocketAddr, method: &str, params: Value) -> Value {
    let (status, body) =
        post(address, "", &json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })).await;
    assert_eq!(status, 200, "{body}");
    let data = body.lines().filter_map(|line| line.strip_prefix("data:")).map(str::trim).find(|data| !data.is_empty());
    serde_json::from_str(data.unwrap_or(&body)).unwrap()
}

/// Calls a tool. Gives its text, or that of its error.
async fn call(address: SocketAddr, tool: &str, arguments: Value) -> Result<String, String> {
    let answer = request(address, "tools/call", json!({ "name": tool, "arguments": arguments })).await;
    let Some(result) = answer.get("result") else { return Err(answer["error"]["message"].to_string()) };
    let text = result["content"][0]["text"].as_str().unwrap().to_owned();
    if result["isError"] == json!(true) { Err(text) } else { Ok(text) }
}

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let start = Instant::now();
    while !done().await {
        assert!(start.elapsed() < Duration::from_secs(10), "still waiting until {what}");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_finds_the_tools_and_uses_them() {
    let pc = machine("pc", ANY_PORT, true, &[]).await;
    let hello =
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } });
    let answer = request(pc.address, "initialize", hello).await;
    assert_eq!(answer["result"]["serverInfo"]["name"], "mcp-kvm");
    assert!(answer["result"]["instructions"].as_str().unwrap().contains("Start with `screenshot`"));

    let answer = request(pc.address, "tools/list", json!({})).await;
    let tools = answer["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    let expected =
        "click drag key move recalibrate_pointer screenshot scroll set_keyboard_layout status type_text zoom";
    assert_eq!(names.join(" "), expected);
    for tool in tools {
        assert!(tool["description"].as_str().unwrap().len() > 15, "{tool}");
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "{tool}");
        for (name, property) in schema["properties"].as_object().unwrap() {
            assert!(property["description"].is_string(), "{} says nothing of {name}: {property}", tool["name"]);
        }
        assert!(schema["properties"]["machine"].is_object(), "{tool}");
    }

    let shot = json!({ "name": "screenshot", "arguments": {} });
    let answer = request(pc.address, "tools/call", shot).await;
    let image = &answer["result"]["content"][1];
    assert_eq!((&image["type"], &image["mimeType"]), (&json!("image"), &json!("image/jpeg")));
    assert!(image["data"].as_str().unwrap().starts_with("/9j/"));

    let text = call(pc.address, "click", json!({ "x": 640, "y": 360, "screenshot": false })).await.unwrap();
    assert!(text.starts_with("Clicked left at (640, 360). Mouse used: absolute pointer"), "{text}");
    assert_eq!(pc.desktop.state().clicks.len(), 1);
    let status: Value = serde_json::from_str(&call(pc.address, "status", json!({})).await.unwrap()).unwrap();
    assert_eq!(status.get("machines"), None, "alone, it speaks of no machine: {status}");

    // What makes no sense is explained.
    let error = call(pc.address, "click", json!({ "x": 5000, "y": 0 })).await.unwrap_err();
    assert!(error.contains("1280x720"), "{error}");
    let error = call(pc.address, "click", json!({ "x": "left" })).await.unwrap_err();
    assert!(error.contains("invalid"), "{error}");
    let error = call(pc.address, "click", json!({ "x": 1, "y": 1, "machine": "pi" })).await.unwrap_err();
    assert!(error.contains(r#"unknown machine "pi"; known: pc"#), "{error}");

    // A page open in a browser of this machine is not an agent.
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
    assert_eq!(post(pc.address, "", &ping).await.0, 200);
    assert_eq!(post(pc.address, "Origin: https://example.com\r\n", &ping).await.0, 403);
    pc.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_machines_lend_each_other_their_kvm() {
    let pi = machine("pi", ANY_PORT, true, &[]).await;
    let pc = machine("pc", ANY_PORT, false, &[pi.address]).await;
    let machines = async |at| {
        let text = call(at, "status", json!({})).await.unwrap();
        serde_json::from_str::<Value>(&text).unwrap()
    };
    until("they are linked", async || machines(pi.address).await.get("machines").is_some()).await;

    // From either side, the only KVM there is gets used.
    for at in [pc.address, pi.address] {
        let status = machines(at).await;
        assert_eq!(status["machine"], "pi", "{status}");
        assert_eq!(status["machines"], json!({ "pi": "ready", "pc": "not plugged in: board, capture dongle" }));
        let text = call(at, "click", json!({ "x": 640, "y": 360, "screenshot": false })).await.unwrap();
        assert!(text.starts_with("[pi] Clicked left at (640, 360)."), "{text}");
    }
    assert_eq!(pi.desktop.state().clicks.len(), 2);
    let answer =
        request(pc.address, "tools/call", json!({ "name": "screenshot", "arguments": { "machine": "pi" } })).await;
    assert_eq!(answer["result"]["content"][1]["type"], "image");
    // An error keeps its words, and says where it comes from.
    let error = call(pc.address, "click", json!({ "x": 5000, "y": 0 })).await.unwrap_err();
    assert!(error.starts_with("pi: ") && error.contains("1280x720"), "{error}");
    let error = call(pi.address, "status", json!({ "machine": "pc" })).await.unwrap_err();
    assert!(error.starts_with("pc: "), "{error}");
    let error = call(pi.address, "status", json!({ "machine": "mac" })).await.unwrap_err();
    assert!(error.contains(r#"unknown machine "mac"; known: pi, pc"#), "{error}");

    // The other machine goes away, and comes back.
    let address = pi.address.to_string();
    pi.stop().await;
    until("the loss is noticed", async || {
        let error = call(pc.address, "click", json!({ "x": 1, "y": 1 })).await.unwrap_err();
        error.contains("no machine has a usable KVM") && error.contains("pi: unreachable: the link is down")
    })
    .await;
    let pi = machine("pi", &address, true, &[]).await;
    until("they are linked again", async || machines(pc.address).await["machines"]["pi"] == "ready").await;
    pc.stop().await;
    pi.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn with_several_kvms_one_must_be_named() {
    let pi = machine("pi", ANY_PORT, true, &[]).await;
    let pc = machine("pc", ANY_PORT, true, &[pi.address]).await;
    until("they are linked", async || {
        call(pc.address, "status", json!({})).await.unwrap() == r#"{"machines":{"pc":"ready","pi":"ready"}}"#
    })
    .await;
    let error = call(pc.address, "click", json!({ "x": 1, "y": 1 })).await.unwrap_err();
    assert!(error.contains("several machines have a usable KVM, name one with `machine`"), "{error}");
    for (named, on) in [("pi", &pi), ("pc", &pc)] {
        let ask = json!({ "x": 100, "y": 100, "screenshot": false, "machine": named });
        assert!(call(pc.address, "click", ask).await.unwrap().starts_with(&format!("[{named}] ")));
        assert_eq!(on.desktop.state().clicks.len(), 1, "{named}");
    }
    pc.stop().await;
    pi.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn half_a_kvm_does_not_take_what_is_for_a_whole_one() {
    // Nobody is there yet at the other end: this machine waits for it all the same.
    let alone = machine_with("alone", ANY_PORT, Has::BoardOnly, &["127.0.0.1:1".parse().unwrap()]).await;
    let ask = json!({ "text": "a", "screenshot": false });
    let error = call(alone.address, "type_text", ask.clone()).await.unwrap_err();
    assert!(error.contains("no machine has a usable KVM") && error.contains("alias-0: unreachable"), "{error}");
    assert!(alone.desktop.state().keys.iter().all(|report| report.keys[0] == 0));
    alone.stop().await;

    let pi = machine("pi", ANY_PORT, true, &[]).await;
    let pc = machine_with("pc", ANY_PORT, Has::BoardOnly, &[pi.address]).await;
    until("they are linked", async || {
        call(pc.address, "type_text", ask.clone()).await == Ok("[pi] Typed 1 character.".into())
    })
    .await;
    // What is said to a board, or put in it, is for the one plugged in here.
    let service = client::Service::find(pc.address).await.unwrap().unwrap();
    let raw = |line: &str| Action::Raw(line.into());
    assert_eq!(service.run(None, raw("!ping")).await.unwrap().text, "[pc] ok mcp-kvm-bridge 1.0.0");
    let flash = Action::Flash(Flash { which: Which::Bridge, image: vec![0; 256] });
    let error = service.run(None, flash).await.unwrap_err();
    assert!(error.starts_with("pc: ") && error.contains("a pretend board has no firmware"), "{error}");
    assert_eq!(service.run(Some("pi"), raw("!ping")).await.unwrap().text, "[pi] ok mcp-kvm-bridge 1.0.0");
    pc.stop().await;
    pi.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_machines_of_the_same_name_are_not_taken_for_one() {
    let (one, other) = (machine("pi", ANY_PORT, true, &[]).await, machine("pi", ANY_PORT, true, &[]).await);
    let pc = machine("pc", ANY_PORT, false, &[one.address, other.address]).await;
    let click = async |machine: Option<&str>| {
        call(pc.address, "click", json!({ "x": 1, "y": 1, "screenshot": false, "machine": machine })).await
    };
    until("it is noticed", async || {
        let status = call(pc.address, "status", json!({ "machine": "pi" })).await;
        status.is_err_and(|error| error.contains("two machines have this name"))
    })
    .await;
    // For good: nobody can tell which one a click would go to.
    let end = Instant::now() + Duration::from_secs(4);
    while Instant::now() < end {
        assert!(click(Some("pi")).await.unwrap_err().contains("two machines have this name"));
        assert!(click(None).await.unwrap_err().contains("no machine has a usable KVM"));
        sleep(Duration::from_millis(100)).await;
    }
    assert!(one.desktop.state().clicks.is_empty() && other.desktop.state().clicks.is_empty());
    for machine in [pc, one, other] {
        machine.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_do_not_mix_their_keys() {
    let pc = machine("pc", ANY_PORT, true, &[]).await;
    let type_text = |text: &'static str| call(pc.address, "type_text", json!({ "text": text, "screenshot": false }));
    let (a, b, c) = tokio::join!(type_text("aaaaaaaaaa"), type_text("bbbbbbbbbb"), type_text("cccccccccc"));
    assert!(a.is_ok() && b.is_ok() && c.is_ok());
    let mut runs = Vec::new();
    for report in pc.desktop.state().keys.iter().filter(|report| report.keys[0] != 0) {
        if runs.last() != Some(&report.keys[0]) {
            runs.push(report.keys[0]);
        }
    }
    assert_eq!(runs.len(), 3, "{runs:?}");
    pc.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_action_goes_on_without_its_client() {
    let pc = machine("pc", ANY_PORT, true, &[]).await;
    let text = "the quick brown fox jumps over the lazy dog ".repeat(4);
    let ask = call(pc.address, "type_text", json!({ "text": text, "screenshot": false }));
    assert!(timeout(Duration::from_millis(700), ask).await.is_err(), "the client left in the middle");
    // The next one waits for its turn, and finds the text whole.
    call(pc.address, "status", json!({})).await.unwrap();
    let typed = pc.desktop.state().keys.iter().filter(|report| report.keys[0] != 0).count();
    assert!(typed >= text.len(), "{typed} of {}", text.len());

    // Waiting is another matter: nobody is left to be told.
    call(pc.address, "screenshot", json!({})).await.unwrap();
    let ask = call(pc.address, "screenshot", json!({ "wait_seconds": 60 }));
    assert!(timeout(Duration::from_millis(500), ask).await.is_err());
    let start = Instant::now();
    call(pc.address, "status", json!({})).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    pc.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_lets_go_when_it_stops() {
    let pc = machine("pc", ANY_PORT, true, &[]).await;
    let (address, desktop) = (pc.address, pc.desktop.clone());
    let held =
        tokio::spawn(async move { call(address, "key", json!({ "keys": "shift+a", "hold_seconds": 20 })).await });
    until("the key is down", async || desktop.state().keys.last().is_some_and(|report| report.keys[0] == 4)).await;
    let start = Instant::now();
    pc.stop().await;
    assert!(start.elapsed() < Duration::from_secs(4), "{:?}", start.elapsed());
    assert_eq!(desktop.state().keys.last(), Some(&Default::default()), "nothing stays held");
    let error = held.await.unwrap().unwrap_err();
    assert!(error.contains("the server is stopping"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_go_through_the_service() {
    assert!(client::Service::find("127.0.0.1:1".parse().unwrap()).await.unwrap().is_none());
    let pc = machine("pc", ANY_PORT, true, &[]).await;
    let service = client::Service::find(pc.address).await.unwrap().unwrap();
    let status = service.run(None, Action::Status).await.unwrap().text;
    assert!(status.contains(r#""layout":"us""#), "{status}");
    assert!(service.run(None, Action::Raw("info".into())).await.unwrap().text.starts_with("ok ver="));
    // It is not one more machine for the others.
    assert!(!call(pc.address, "status", json!({})).await.unwrap().contains("machines"));
    // A client that starts its own server outlives a restart of the service.
    let address = pc.address.to_string();
    pc.stop().await;
    assert!(service.run(None, Action::Status).await.unwrap_err().contains("the mcp-kvm service has stopped"));
    let pc = machine("pc", &address, true, &[]).await;
    service.run(None, Action::Status).await.unwrap();
    pc.stop().await;
}
