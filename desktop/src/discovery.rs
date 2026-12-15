//! LAN discovery over mDNS / DNS-SD (`_ferry._udp`). The iPad side publishes and browses
//! the same service through Apple's Bonjour, so the two find each other.
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

pub const SERVICE: &str = "_ferry._udp.local.";

pub struct Discovery {
    daemon: ServiceDaemon,
    me: Mutex<Option<ServiceInfo>>,
    id: String,
    port: u16,
    fp: String,
    pub peers: Arc<Mutex<HashMap<String, Value>>>,
}

fn private(ip: &IpAddr) -> bool {
    ferry_core::proto::lan_ok(*ip) && !ip.is_loopback()
}

impl Discovery {
    pub fn start(id: String, name: &str, kind: &str, fp: String, port: u16, on_change: impl Fn(Vec<Value>) + Send + 'static) -> Result<Arc<Discovery>, String> {
        let daemon = ServiceDaemon::new().map_err(|e| e.to_string())?;
        let d = Arc::new(Discovery { daemon, me: Mutex::new(None), id, port, fp, peers: Default::default() });
        d.publish(name, kind)?;
        let rx = d.daemon.browse(SERVICE).map_err(|e| e.to_string())?;
        let (peers, me) = (d.peers.clone(), d.id.clone());
        std::thread::spawn(move || {
            // fullname -> peer id, so removals can be mapped back.
            let mut names: HashMap<String, String> = HashMap::new();
            while let Ok(ev) = rx.recv() {
                let changed = match ev {
                    ServiceEvent::ServiceResolved(info) => {
                        let pid = info.get_property_val_str("id").unwrap_or(info.get_fullname()).to_string();
                        let fp = info.get_property_val_str("fp").unwrap_or("").to_string();
                        let mut all: Vec<IpAddr> = info.get_addresses_v4().into_iter().map(|a| IpAddr::V4(*a)).filter(private).collect();
                        all.sort();
                        let addr = all.first().copied();
                        if pid == me || fp.len() != 64 || addr.is_none() {
                            false
                        } else {
                            names.insert(info.get_fullname().to_string(), pid.clone());
                            let p = json!({
                                "id": pid, "fp": fp, "port": info.get_port(), "addr": addr.unwrap().to_string(),
                                "addrs": all.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                                "name": info.get_property_val_str("n").unwrap_or("未命名设备"),
                                "kind": info.get_property_val_str("k").unwrap_or("desktop"),
                            });
                            peers.lock().unwrap().insert(pid, p.clone()) != Some(p)
                        }
                    }
                    ServiceEvent::ServiceRemoved(_, full) => match names.remove(&full) {
                        Some(pid) => peers.lock().unwrap().remove(&pid).is_some(),
                        None => false,
                    },
                    _ => false,
                };
                if changed {
                    let mut list: Vec<Value> = peers.lock().unwrap().values().cloned().collect();
                    list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
                    on_change(list);
                }
            }
        });
        Ok(d)
    }

    /// (Re)announce this device; called again after a rename.
    pub fn publish(&self, name: &str, kind: &str) -> Result<(), String> {
        let mut me = self.me.lock().unwrap();
        if let Some(old) = me.take() {
            let _ = self.daemon.unregister(old.get_fullname());
        }
        let host = format!("ferry-{}.local.", &self.id);
        let props = [("id", self.id.as_str()), ("n", name), ("k", kind), ("fp", self.fp.as_str()), ("v", "5")];
        let info = ServiceInfo::new(SERVICE, &self.id, &host, "", self.port, &props[..])
            .map_err(|e| e.to_string())?
            .enable_addr_auto();
        self.daemon.register(info.clone()).map_err(|e| e.to_string())?;
        *me = Some(info);
        Ok(())
    }
}
