"""Ferry/5 correctness tests (FERRY_TRANSPORT=quic|tcp|auto). Needs root (network namespaces + TUN). Run: python3 -B test_ferry4.py"""
import hashlib,json,os,shutil,signal,subprocess,sys,tempfile,time,unittest
from pathlib import Path

HERE=Path(__file__).resolve().parent
BIN=Path(os.environ.get("FERRY5_BIN",HERE.parent/"target/release/ferry"))
TR=os.environ.get("FERRY_TRANSPORT","auto")
LAB=HERE/"netlab.sh"
A,B="10.77.0.1","10.77.0.2"

def sha(p):
    with open(p,"rb") as f:return hashlib.file_digest(f,"sha256").hexdigest()

def lab(*args):subprocess.run([str(LAB),*args],check=True)

class Base(unittest.TestCase):
    link=["--rate","400"]
    @classmethod
    def setUpClass(cls):
        lab("up",*cls.link)
        cls.root=Path(tempfile.mkdtemp(prefix="f4t-"))
        subprocess.run(["openssl","req","-x509","-newkey","ec","-pkeyopt","ec_paramgen_curve:prime256v1","-nodes",
                        "-days","1","-subj","/CN=t","-keyout",str(cls.root/"key.pem"),"-out",str(cls.root/"cert.pem")],
                       check=True,capture_output=True)
    @classmethod
    def tearDownClass(cls):
        lab("down");shutil.rmtree(cls.root,ignore_errors=True)
    def setUp(self):
        self.d=Path(tempfile.mkdtemp(dir=self.root))
        subprocess.run([BIN,"invite","--cert",self.root/"cert.pem","--out",self.d/"invite.json"],check=True)
        self.rx=None
    def tearDown(self):
        self.stop_rx();lab("restore")
    def start_rx(self,*extra,once=True):
        argv=["ip","netns","exec","f4b",str(BIN),"receive","--cert",str(self.root/"cert.pem"),"--key",str(self.root/"key.pem"),
              "--invite",str(self.d/"invite.json"),"--out",str(self.d/"inbox"),"--bind",B,"--port","7945",*extra]
        if once:argv.append("--once")
        self.rx=subprocess.Popen(argv,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        assert "receiver on" in self.rx.stdout.readline()
    def stop_rx(self,sig=signal.SIGTERM):
        if self.rx and self.rx.poll() is None:
            self.rx.send_signal(sig);self.rx.wait(5)
        if self.rx:self.rx.stdout.close();self.rx.stderr.close()
        self.rx=None
    def send(self,path,*extra,check=True,timeout=120):
        p=subprocess.run(["ip","netns","exec","f4a",str(BIN),"send","--invite",str(self.d/"invite.json"),"--host",B,
                          "--port","7945","--transport",TR,*extra,str(path)],capture_output=True,text=True,timeout=timeout)
        if check:self.assertEqual(p.returncode,0,p.stderr)
        return json.loads(p.stdout) if p.returncode==0 else p
    def send_bg(self,path,*extra):
        return subprocess.Popen(["ip","netns","exec","f4a",str(BIN),"send","--invite",str(self.d/"invite.json"),"--host",B,
                                 "--port","7945","--transport",TR,*extra,str(path)],stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    def make(self,name,size):
        p=self.d/name
        with open(p,"wb") as f:
            left=size
            while left:
                n=min(left,1<<24);f.write(os.urandom(n));left-=n
        return p
    def out(self,res,name):
        return self.d/"inbox"/res["job"]/"files"/name
    def check_same(self,src,res):
        self.assertEqual(sha(src),sha(self.out(res,src.name)))

class Basic(Base):
    def test_sizes_and_unicode_name(self):
        for name,size in (("empty.bin",0),("one.bin",1),("edge.bin",1<<20),("tail.bin",(1<<20)+1),("文件 测试.bin",3_500_000)):
            with self.subTest(name=name):
                self.setUp();src=self.make(name,size);self.start_rx()
                res=self.send(src,"--lanes","3");self.rx.wait(5)
                self.check_same(src,res);self.assertEqual(res["data_bytes"],size)
                self.assertEqual(res["reconnects"],0)
    def test_compressible_and_mixed_content(self):
        p=self.d/"mixed.bin"
        text=subprocess.run("tar cf - -C /usr/lib/python3.12 . 2>/dev/null | head -c 20000000",shell=True,capture_output=True).stdout
        with open(p,"wb") as f:
            f.write(text[:9_000_000]);f.write(os.urandom(6_000_000));f.write(text[9_000_000:15_000_000]);f.write(b"\0"*3_000_123)
        self.start_rx();res=self.send(p);self.rx.wait(5)
        self.check_same(p,res);self.assertGreater(res["zstd_chunks"],0)
        self.assertLess(res["wire_bytes"],res["data_bytes"]*0.75)
        if TR!="tcp":self.assertEqual(res["transport"],"quic")
    def test_compression_off_and_fixed(self):
        p=self.make("r.bin",5_000_000)
        for mode in ("off","9"):
            with self.subTest(mode=mode):
                self.setUp();src=self.make("z.bin",3_000_000);self.start_rx()
                res=self.send(src,"--compress",mode);self.rx.wait(5);self.check_same(src,res)
                self.assertEqual(res["zstd_chunks"],0)
    def test_wrong_token(self):
        src=self.make("a.bin",1000);self.start_rx(once=False)
        inv=json.loads((self.d/"invite.json").read_text());inv["token"]="00"*32
        (self.d/"bad.json").write_text(json.dumps(inv))
        p=subprocess.run(["ip","netns","exec","f4a",str(BIN),"send","--invite",str(self.d/"bad.json"),"--host",B,
                          "--port","7945",str(src)],capture_output=True,text=True,timeout=30)
        self.assertNotEqual(p.returncode,0);self.assertIn("invalid invitation",p.stderr)
        self.assertFalse(any((self.d/"inbox").glob("*/files")))
    def test_wrong_pin(self):
        src=self.make("a.bin",1000);self.start_rx(once=False)
        inv=json.loads((self.d/"invite.json").read_text());inv["cert_sha256"]="11"*32
        (self.d/"bad.json").write_text(json.dumps(inv))
        p=subprocess.run(["ip","netns","exec","f4a",str(BIN),"send","--invite",str(self.d/"bad.json"),"--host",B,
                          "--port","7945","--patience-s","2",str(src)],capture_output=True,text=True,timeout=30)
        self.assertNotEqual(p.returncode,0);self.assertIn("pin",p.stderr)
    def test_completed_job_replays_receipt_without_data(self):
        src=self.make("r.bin",5_000_000);self.start_rx(once=False)
        first=self.send(src);second=self.send(src)
        self.assertEqual(first["root"],second["root"]);self.assertEqual(second["data_bytes"],0)
        self.check_same(src,first)
    def test_second_file_same_receiver(self):
        a=self.make("a.bin",3_000_000);b=self.make("b.bin",3_000_000);self.start_rx(once=False)
        ra=self.send(a);rb=self.send(b)
        self.check_same(a,ra);self.check_same(b,rb)
    def test_verify_disk_mode(self):
        src=self.make("v.bin",40_000_000);self.start_rx("--verify-disk")
        self.check_same(src,self.send(src))

class Faults(Base):
    link=["--rate","200","--delay","2"]   # slow enough (~25 MB/s) to interrupt
    def test_receiver_killed_then_restarted(self):
        src=self.make("k.bin",200_000_000);self.start_rx()
        tx=self.send_bg(src,"--lanes","4")
        time.sleep(4);self.stop_rx(signal.SIGKILL)
        time.sleep(1);self.start_rx()
        o,e=tx.communicate(timeout=120);self.assertEqual(tx.returncode,0,e);res=json.loads(o)
        self.check_same(src,res);self.assertGreater(res["reconnects"],0)
        # Chunks the dead receiver had made durable are not sent again (bounded resend).
        self.assertLess(res["data_bytes"],len(b"")+200_000_000*1.6)
    def test_corrupt_staged_chunk_is_resent(self):
        src=self.make("c.bin",150_000_000);self.start_rx()
        tx=self.send_bg(src,"--lanes","2")
        time.sleep(4);self.stop_rx(signal.SIGKILL);tx.send_signal(signal.SIGKILL);tx.wait()
        stage=next((self.d/"inbox"/".ferry4").iterdir())
        journal=(stage/"journal.log").read_bytes();self.assertGreater(len(journal),44*4)
        idx=[int.from_bytes(journal[i:i+4],"little") for i in range(0,44*4,44)]
        with open(stage/"data.part","r+b") as f:
            for i in idx:
                f.seek(i*(1<<20)+123);b=f.read(1);f.seek(i*(1<<20)+123);f.write(bytes([b[0]^0xff]))
        self.start_rx();res=self.send(src,"--lanes","2")
        self.check_same(src,res)
        held=len(journal)//44
        self.assertEqual(res["reused_chunks"],held-4)
    def test_short_outage_same_connections(self):
        src=self.make("o.bin",120_000_000);self.start_rx()
        tx=self.send_bg(src,"--lanes","4");time.sleep(2)
        lab("outage");time.sleep(3);lab("restore")
        o,e=tx.communicate(timeout=120);self.assertEqual(tx.returncode,0,e);self.check_same(src,json.loads(o))
    def test_long_outage_reconnects(self):
        src=self.make("l.bin",120_000_000);self.start_rx()
        tx=self.send_bg(src,"--lanes","4");time.sleep(2)
        lab("outage");time.sleep(16);lab("restore")   # > TCP_USER_TIMEOUT: lanes die and rejoin
        o,e=tx.communicate(timeout=120);self.assertEqual(tx.returncode,0,e);res=json.loads(o)
        self.check_same(src,res);self.assertGreater(res["reconnects"],0)
    def test_source_modified_mid_transfer(self):
        src=self.make("m.bin",150_000_000);self.start_rx(once=False)
        tx=self.send_bg(src,"--lanes","2");time.sleep(2)
        with open(src,"r+b") as f:f.seek(140_000_000);f.write(b"changed")
        o,e=tx.communicate(timeout=120)
        self.assertNotEqual(tx.returncode,0);self.assertIn("changed",e)
        self.assertFalse(any((self.d/"inbox").glob("*/files/*")))

if __name__=="__main__":
    if not BIN.exists():sys.exit(f"build first: {BIN}")
    unittest.main(verbosity=2)
