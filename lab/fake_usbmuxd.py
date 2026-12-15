"""A stand-in for Apple's usbmuxd, speaking the real wire protocol (16-byte header + XML
plist; Listen / Attached / Detached / Connect with the port byte-swapped). Each Connect
becomes a TCP connection to DEVICE_IP:port, so the lab link plays the role of the cable.
SIGUSR1 = unplug (Detached, every tunnel cut), SIGUSR2 = plug back in.
usage: fake_usbmuxd.py LISTEN_PORT DEVICE_IP"""
import asyncio,plistlib,signal,struct,sys

PORT,DEV_IP=int(sys.argv[1]),sys.argv[2]
DEV=1
state={"plugged":True,"listeners":set(),"tunnels":set()}

def msg(d,tag=0):
    b=plistlib.dumps(d,fmt=plistlib.FMT_XML)
    return struct.pack("<IIII",16+len(b),1,8,tag)+b

def attached():
    return msg({"MessageType":"Attached","DeviceID":DEV,
        "Properties":{"ConnectionType":"USB","DeviceID":DEV,"SerialNumber":"00008103-FAKECABLE","ProductID":4776}})

async def read_msg(r):
    h=await r.readexactly(16)
    n,ver,kind,tag=struct.unpack("<IIII",h)
    assert ver==1 and kind==8,(ver,kind)
    return plistlib.loads(await r.readexactly(n-16)),tag

async def pipe(r,w):
    try:
        while True:
            b=await r.read(1<<18)
            if not b:break
            w.write(b);await w.drain()
    except Exception:pass
    finally:
        try:w.close()
        except Exception:pass

async def client(r,w):
    try:
        d,tag=await read_msg(r)
    except Exception:
        w.close();return
    t=d.get("MessageType")
    if t=="Listen":
        w.write(msg({"MessageType":"Result","Number":0},tag))
        if state["plugged"]:w.write(attached())
        await w.drain();state["listeners"].add(w)
        try:await r.read()
        finally:state["listeners"].discard(w)
    elif t=="Connect":
        port=struct.unpack("<H",struct.pack(">H",d["PortNumber"]))[0]
        if not state["plugged"] or d["DeviceID"]!=DEV:
            w.write(msg({"MessageType":"Result","Number":2},tag));await w.drain();w.close();return
        try:dr,dw=await asyncio.open_connection(DEV_IP,port)
        except OSError:
            w.write(msg({"MessageType":"Result","Number":3},tag));await w.drain();w.close();return
        w.write(msg({"MessageType":"Result","Number":0},tag));await w.drain()
        pair=(w,dw);state["tunnels"].add(pair)
        await asyncio.gather(pipe(r,dw),pipe(dr,w))
        state["tunnels"].discard(pair)
    else:
        w.write(msg({"MessageType":"Result","Number":1},tag));await w.drain();w.close()

def unplug():
    state["plugged"]=False
    for w in list(state["listeners"]):
        w.write(msg({"MessageType":"Detached","DeviceID":DEV}))
    for a,b in list(state["tunnels"]):
        for x in (a,b):
            try:x.transport.abort()
            except Exception:pass
    state["tunnels"].clear()

def plug():
    state["plugged"]=True
    for w in list(state["listeners"]):w.write(attached())

async def main():
    loop=asyncio.get_running_loop()
    loop.add_signal_handler(signal.SIGUSR1,unplug)
    loop.add_signal_handler(signal.SIGUSR2,plug)
    srv=await asyncio.start_server(client,"127.0.0.1",PORT)
    print("ready",flush=True)
    async with srv:await srv.serve_forever()

asyncio.run(main())
