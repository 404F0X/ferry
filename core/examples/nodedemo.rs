//! Test harness: a Node driven by JSON lines on stdin, events as JSON lines on stdout.
//! usage: nodedemo NAME DATA_DIR OUT_DIR [PORT] [USB_ROLE host|device]
use ferry_core::node::{Node, NodeConfig};
use std::io::{BufRead, Write};
use std::sync::Arc;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let cfg = NodeConfig {
        name: a[1].clone(), kind: "desktop".into(), data_dir: a[2].clone().into(), out_dir: a[3].clone().into(),
        port: a.get(4).and_then(|p| p.parse().ok()).unwrap_or(0),
        usb: a.get(5).cloned().unwrap_or_default(),
    };
    let out = Arc::new(std::sync::Mutex::new(std::io::stdout()));
    let o2 = out.clone();
    let node = Node::start(cfg, Arc::new(move |v| {
        let mut o = o2.lock().unwrap();
        let _ = writeln!(o, "{v}");
        let _ = o.flush();
    })).expect("start");
    {
        let mut o = out.lock().unwrap();
        let _ = writeln!(o, "{}", serde_json::json!({"ev": "ready", "info": node.info()}));
        let _ = o.flush();
    }
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let req: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
        let r = node.call(&req);
        let mut o = out.lock().unwrap();
        let _ = writeln!(o, "{}", serde_json::json!({"ev": "reply", "req": req["cmd"], "r": r}));
        let _ = o.flush();
    }
}
