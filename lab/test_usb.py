"""Cable transfers through a fake usbmuxd: the computer (host) in f4a, the iPad (device) in
f4b; the lab link stands in for the USB cable. Needs root. Run: python3 -B lab/test_usb.py"""
import os,shutil,signal,subprocess,sys,tempfile,time,unittest
from pathlib import Path
sys.path.insert(0,str(Path(__file__).resolve().parent))
from test_node import NodeProc,LAB,sha,HERE

MUX_PORT=27999
B_ADDR="10.77.0.2"

class UsbTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        subprocess.run([str(LAB),"up","--rate","400","--delay","1"],check=True)
    @classmethod
    def tearDownClass(cls):
        subprocess.run([str(LAB),"down"])
    def setUp(self):
        self.d=Path(tempfile.mkdtemp(prefix="usbt-"))
        self.mux=subprocess.Popen(["ip","netns","exec","f4a",sys.executable,"-I",str(HERE/"fake_usbmuxd.py"),str(MUX_PORT),B_ADDR],
            stdout=subprocess.PIPE,text=True)
        self.assertEqual(self.mux.stdout.readline().strip(),"ready")
        # The iPad first, as in real life the app is usually open before the cable goes in.
        self.pad=NodeProc("f4b","Ray 的 iPad",self.d/"pad",0,"device",{"FERRY_HUB_BIND":B_ADDR})
        self.pc=NodeProc("f4a","Ray 的 Windows",self.d/"pc",0,"host",{"FERRY_USBMUXD":f"127.0.0.1:{MUX_PORT}"})
        self.pc_peer=self.pc.wait(lambda e:e["ev"]=="usb_peers" and e["peers"],20)["peers"][0]
        self.pad_peer=self.pad.wait(lambda e:e["ev"]=="usb_peers" and e["peers"],20)["peers"][0]
    def tearDown(self):
        self.pc.stop();self.pad.stop();self.mux.kill();self.mux.wait();self.mux.stdout.close();shutil.rmtree(self.d,ignore_errors=True)
    def mk(self,rel,size):
        p=self.d/"src"/rel;p.parent.mkdir(parents=True,exist_ok=True);p.write_bytes(os.urandom(size));return p
    def xfer(self,src,dst,peer,files,accept=True,timeout=120):
        sid=src.call(cmd="send",peer=peer,files=[str(f) for f in files])["id"]
        off=dst.wait(lambda e:e["ev"]=="offer",20)
        dst.call(cmd="respond",id=off["id"],accept=accept)
        return sid,off

    def test_peers_announced_both_ways(self):
        self.assertTrue(self.pc_peer["usb"]);self.assertEqual(self.pc_peer["name"],"Ray 的 iPad")
        self.assertEqual(self.pc_peer["fp"],self.pad.info["fp"])
        self.assertEqual(self.pad_peer["name"],"Ray 的 Windows");self.assertEqual(self.pad_peer["fp"],self.pc.info["fp"])
        self.assertEqual(self.pc.call(cmd="usb_peers")["peers"][0]["id"],self.pc_peer["id"])

    def test_pc_to_ipad(self):
        files=[self.mk("movie.mov",80_000_000),self.mk("照片.heic",3_000_000),self.mk("empty",0)]
        sid,off=self.xfer(self.pc,self.pad,self.pc_peer,files)
        done=self.pad.wait(lambda e:e["ev"]=="recv" and e["state"]=="done",120)
        s=self.pc.wait(lambda e:e["ev"]=="send" and e["id"]==sid and e["state"]=="done",30)
        self.assertEqual(s["stats"]["addr"],"usb")
        self.assertEqual({f["transport"] for f in s["stats"]["files"]},{"tcp"})
        got={Path(p).name:p for p in done["paths"]}
        for f in files:self.assertEqual(sha(f),sha(got[f.name]))
        print(f"\n  cable PC->iPad: {s['stats']['files'][0]['file_MBps']:.1f} MB/s",file=sys.stderr)

    def test_ipad_to_pc(self):
        files=[self.mk("clip.mp4",80_000_000),self.mk("notes.txt",1234)]
        sid,off=self.xfer(self.pad,self.pc,self.pad_peer,files)
        done=self.pc.wait(lambda e:e["ev"]=="recv" and e["state"]=="done",120)
        s=self.pad.wait(lambda e:e["ev"]=="send" and e["id"]==sid and e["state"]=="done",30)
        self.assertEqual(s["stats"]["addr"],"usb")
        got={Path(p).name:p for p in done["paths"]}
        for f in files:self.assertEqual(sha(f),sha(got[f.name]))
        print(f"\n  cable iPad->PC: {s['stats']['files'][0]['file_MBps']:.1f} MB/s",file=sys.stderr)

    def test_reject_over_cable(self):
        sid,off=self.xfer(self.pad,self.pc,self.pad_peer,[self.mk("no.bin",1000)],accept=False)
        self.pad.wait(lambda e:e["ev"]=="send" and e["state"]=="rejected",20)

    def test_sender_cancels_over_cable(self):
        sid,off=self.xfer(self.pad,self.pc,self.pad_peer,[self.mk("big.bin",300_000_000)])
        self.pc.wait(lambda e:e["ev"]=="recv" and e.get("bytes",0)>10_000_000,60)
        self.pad.call(cmd="cancel",id=sid,dir="send")
        self.pad.wait(lambda e:e["ev"]=="send" and e["state"]=="canceled",15)
        self.pc.wait(lambda e:e["ev"]=="recv" and e["state"]=="canceled",10)

    def test_unplug_and_replug_resumes(self):
        f=self.mk("long.bin",300_000_000)
        sid,off=self.xfer(self.pc,self.pad,self.pc_peer,[f])
        self.pad.wait(lambda e:e["ev"]=="recv" and e.get("bytes",0)>30_000_000,60)
        self.mux.send_signal(signal.SIGUSR1)                 # cable out
        self.pc.wait(lambda e:e["ev"]=="usb_peers" and not e["peers"],10)
        time.sleep(2)
        self.mux.send_signal(signal.SIGUSR2)                 # cable back in
        self.pc.wait(lambda e:e["ev"]=="usb_peers" and e["peers"],20)
        done=self.pad.wait(lambda e:e["ev"]=="recv" and e["state"]=="done",120)
        s=self.pc.wait(lambda e:e["ev"]=="send" and e["id"]==sid and e["state"]=="done",30)
        self.assertEqual(sha(f),sha(done["paths"][0]))
        self.assertGreater(s["stats"]["files"][0]["reconnects"],0)

    def test_cable_gone_fails_cleanly(self):
        self.mux.send_signal(signal.SIGUSR1)
        self.pc.wait(lambda e:e["ev"]=="usb_peers" and not e["peers"],10)
        r=self.pc.call(cmd="send",peer=self.pc_peer,files=[str(self.mk("x.bin",10))])
        self.assertIn("cable",r.get("error",""))

if __name__=="__main__":unittest.main(verbosity=2)
