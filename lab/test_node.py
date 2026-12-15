"""Two app nodes across the lab link: ask/accept/reject, multi-file, cancel from either side.
Needs root (network namespaces). Run: python3 -B lab/test_node.py"""
import hashlib,json,os,queue,shutil,subprocess,tempfile,threading,time,unittest
from pathlib import Path

HERE=Path(__file__).resolve().parent
DEMO=Path(os.environ.get("NODEDEMO",HERE.parent/"target/release/examples/nodedemo"))
LAB=HERE/"netlab.sh"
B_ADDR,B_PORT="10.77.0.2",53318

def sha(p):
    with open(p,"rb") as f:return hashlib.file_digest(f,"sha256").hexdigest()

class NodeProc:
    def __init__(self,ns,name,root,port=0,usb="",env=None):
        self.root=root;self.out=root/"Downloads";self.q=queue.Queue();self.events=[]
        self.p=subprocess.Popen(["ip","netns","exec",ns,str(DEMO),name,str(root/"data"),str(self.out),str(port),usb],
            stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,text=True,
            env={**os.environ,**(env or {})})
        threading.Thread(target=self._read,daemon=True).start()
        self.info=self.wait(lambda e:e["ev"]=="ready")["info"]
    def _read(self):
        for line in self.p.stdout:
            try:self.q.put(json.loads(line))
            except ValueError:pass
    def call(self,**req):
        self.p.stdin.write(json.dumps(req)+"\n");self.p.stdin.flush()
        return self.wait(lambda e:e["ev"]=="reply")["r"]
    def wait(self,pred,timeout=60):
        end=time.time()+timeout
        for e in self.events:
            if pred(e):self.events.remove(e);return e
        while time.time()<end:
            try:e=self.q.get(timeout=max(0.01,end-time.time()))
            except queue.Empty:break
            if pred(e):return e
            self.events.append(e)
        raise AssertionError(f"timeout waiting; recent: {self.events[-5:]}")
    def stop(self):
        self.p.kill();self.p.wait()
        for f in (self.p.stdin,self.p.stdout):
            try:f.close()
            except Exception:pass

class NodeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        subprocess.run([str(LAB),"up","--rate","200","--delay","2"],check=True)
    @classmethod
    def tearDownClass(cls):
        subprocess.run([str(LAB),"down"])
    def setUp(self):
        self.d=Path(tempfile.mkdtemp(prefix="nodet-"))
        self.a=NodeProc("f4a","Ray 的 Windows",self.d/"a")
        self.b=NodeProc("f4b","Ray 的 iPad",self.d/"b",B_PORT)
        self.peer=dict(addr=B_ADDR,port=B_PORT,fp=self.b.info["fp"])
    def tearDown(self):
        self.a.stop();self.b.stop();shutil.rmtree(self.d,ignore_errors=True)
    def mk(self,rel,size,text=False):
        p=self.d/"src"/rel;p.parent.mkdir(parents=True,exist_ok=True)
        if text:
            data=(b"fn main() { println!(\"ferry\"); }\n"*(size//34+1))[:size]
            p.write_bytes(data)
        else:p.write_bytes(os.urandom(size))
        return p
    def send(self,files):
        return self.a.call(cmd="send",peer=self.peer,files=[str(f) for f in files])["id"]

    def test_accept_multi_file(self):
        files=[self.mk("code.rs",20_000_000,True),self.mk("random.bin",30_000_000),self.mk("empty.txt",0),
               self.mk("照片 1.jpg",2_000_000),self.mk("x/a.txt",1000),self.mk("y/a.txt",2000)]
        sid=self.send(files)
        off=self.b.wait(lambda e:e["ev"]=="offer")
        self.assertEqual(off["from"]["name"],"Ray 的 Windows");self.assertEqual(len(off["files"]),6)
        self.assertEqual(off["total"],sum(f.stat().st_size for f in files))
        self.b.call(cmd="respond",id=off["id"],accept=True)
        done=self.b.wait(lambda e:e["ev"]=="recv" and e["state"]=="done",120)
        self.a.wait(lambda e:e["ev"]=="send" and e["id"]==sid and e["state"]=="done",30)
        got={Path(p).name:p for p in done["paths"]}
        self.assertEqual(sorted(got),sorted(["code.rs","random.bin","empty.txt","照片 1.jpg","a.txt","a (1).txt"]))
        for f in files[:4]:self.assertEqual(sha(f),sha(got[f.name]),f.name)
        self.assertEqual({sha(got["a.txt"]),sha(got["a (1).txt"])},{sha(files[4]),sha(files[5])})
        for p in got.values():self.assertTrue(p.startswith(str(self.b.out)))
        # Same file again -> a new copy, not a silent replay.
        sid2=self.send([files[3]]);off2=self.b.wait(lambda e:e["ev"]=="offer")
        self.b.call(cmd="respond",id=off2["id"],accept=True)
        d2=self.b.wait(lambda e:e["ev"]=="recv" and e["id"]==off2["id"] and e["state"]=="done",60)
        self.assertEqual(Path(d2["paths"][0]).name,"照片 1 (1).jpg");self.assertEqual(sha(d2["paths"][0]),sha(files[3]))

    def test_reject(self):
        sid=self.send([self.mk("r.bin",1000)])
        off=self.b.wait(lambda e:e["ev"]=="offer");self.b.call(cmd="respond",id=off["id"],accept=False)
        self.a.wait(lambda e:e["ev"]=="send" and e["state"]=="rejected",20)
        self.assertFalse(self.b.out.exists() and any(self.b.out.iterdir()))

    def test_sender_cancels_midway(self):
        sid=self.send([self.mk("big.bin",200_000_000)])
        off=self.b.wait(lambda e:e["ev"]=="offer");self.b.call(cmd="respond",id=off["id"],accept=True)
        self.b.wait(lambda e:e["ev"]=="recv" and e.get("bytes",0)>20_000_000,60)
        self.a.call(cmd="cancel",id=sid,dir="send")
        self.a.wait(lambda e:e["ev"]=="send" and e["state"]=="canceled",15)
        self.b.wait(lambda e:e["ev"]=="recv" and e["state"]=="canceled",10)

    def test_receiver_cancels_midway(self):
        sid=self.send([self.mk("big.bin",200_000_000)])
        off=self.b.wait(lambda e:e["ev"]=="offer");self.b.call(cmd="respond",id=off["id"],accept=True)
        self.b.wait(lambda e:e["ev"]=="recv" and e.get("bytes",0)>20_000_000,60)
        self.b.call(cmd="cancel",id=off["id"],dir="recv")
        self.b.wait(lambda e:e["ev"]=="recv" and e["state"]=="canceled",5)
        self.a.wait(lambda e:e["ev"]=="send" and e["state"]=="canceled_by_peer",30)

    def test_offer_withdrawn(self):
        sid=self.send([self.mk("w.bin",1000)])
        off=self.b.wait(lambda e:e["ev"]=="offer")
        self.a.call(cmd="cancel",id=sid,dir="send")
        self.a.wait(lambda e:e["ev"]=="send" and e["state"]=="canceled",10)
        self.b.wait(lambda e:e["ev"]=="offer_closed" and e["id"]==off["id"],10)

    def test_unreachable_first_address(self):
        # Like a PC advertising a Hyper-V/WSL adapter first: that address never answers.
        self.peer.update(addr="10.77.0.99",addrs=["10.77.0.99",B_ADDR])
        f=self.mk("v.bin",5_000_000)
        sid=self.send([f])
        off=self.b.wait(lambda e:e["ev"]=="offer",20);self.b.call(cmd="respond",id=off["id"],accept=True)
        self.a.wait(lambda e:e["ev"]=="send" and e["state"]=="done",60)

    def test_progress_is_smooth(self):
        f=self.mk("smooth.bin",100_000_000)
        sid=self.send([f])
        off=self.b.wait(lambda e:e["ev"]=="offer");self.b.call(cmd="respond",id=off["id"],accept=True)
        seen=[0]
        while True:
            e=self.b.wait(lambda e:e["ev"]=="recv",60)
            if e["state"]=="done":break
            seen.append(e["bytes"])
        jumps=[b-a for a,b in zip(seen,seen[1:])]
        self.assertGreater(len(seen),15,seen)
        self.assertLess(max(jumps),12_000_000,jumps)

    def test_wrong_fingerprint_refused(self):
        self.peer["fp"]="ab"*32
        self.send([self.mk("p.bin",1000)])
        e=self.a.wait(lambda e:e["ev"]=="send" and e["state"]=="failed",30)
        with self.assertRaises(AssertionError):self.b.wait(lambda e:e["ev"]=="offer",2)

if __name__=="__main__":unittest.main(verbosity=2)
