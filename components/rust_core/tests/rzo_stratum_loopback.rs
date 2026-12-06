//! Host-only TCP integration test. The peer validates wire fields independently
//! using JSON or fixed binary offsets. SV2 frames are plaintext here; the Noise
//! transport, real pool policy and physical ASICs are not exercised.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use rust_core::mining::{jobs, rolled_header_version, v1_submit_bits};
use rust_core::pool::{coinbase_verify::Handle as Coinbase, dispatch, stats::Handle as Stats};
use rust_core::pool::stratum_v1::{self as v1, connection as c1, lines::LineBuffer, session::Session as S1};
use rust_core::pool::stratum_v2::{connection as c2, protocol as p2, session::{ExtendedJob, Session as S2}};
use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(30);
const NONCE: u32 = 0x12345678;
const NTIME: u32 = 0x66f00000;
const MASK: u32 = 0x1fffe000;

fn sockets() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    for s in [&client, &server] {
        s.set_read_timeout(Some(WAIT)).unwrap();
        s.set_write_timeout(Some(WAIT)).unwrap();
        s.set_nodelay(true).unwrap();
    }
    (client, server)
}

struct Socket(TcpStream);
impl c1::Io for Socket {
    fn send(&mut self, data: &[u8]) -> c1::Transfer {
        match self.0.write(data) {
            Ok(0) => c1::Transfer::Zero,
            Ok(n) => c1::Transfer::Bytes(n),
            Err(_) => c1::Transfer::Error(5),
        }
    }
    fn recv(&mut self, data: &mut [u8]) -> c1::Transfer {
        match self.0.read(data) {
            Ok(0) => c1::Transfer::Zero,
            Ok(n) => c1::Transfer::Bytes(n),
            Err(_) => c1::Transfer::Error(5),
        }
    }
    fn is_connected(&mut self) -> bool { true }
    fn delay_ms(&mut self, ms: u32) { thread::sleep(Duration::from_millis(ms as u64)); }
}

fn read_json(r: &mut BufReader<TcpStream>) -> Value {
    let mut line = String::new();
    assert!(r.read_line(&mut line).unwrap() > 0);
    serde_json::from_str(&line).unwrap()
}
fn write_json(w: &mut TcpStream, v: Value) {
    let bytes = format!("{v}\n").into_bytes();
    // Deliberately split every JSON record on the transport.
    let mid = bytes.len() / 2;
    w.write_all(&bytes[..mid]).unwrap();
    w.write_all(&bytes[mid..]).unwrap();
}
fn notify(id: &str) -> Value {
    json!({"id":null,"method":"mining.notify","params":[id,
        "00".repeat(32),
        "01000000010000000000000000000000000000000000000000000000000000000000000000ffffffff2003",
        "ffffffff0100f2052a01000000160014000000000000000000000000000000000000000000",
        [],"20006000","1703a30c","66f00000",true]})
}

#[derive(Default)]
struct Rec { first: bool, failed: bool, notifies: usize }
impl dispatch::V1Hooks for Rec {
    fn setup_failed(&mut self, _: i32) { self.failed = true; }
    fn take_first_job(&mut self, _: i32) -> bool { std::mem::take(&mut self.first) }
    fn valid_notify(&mut self, _: i32) { self.notifies += 1; }
    // Payout validation is covered by separate coinbase tests and GBT regtest.
    fn process_coinbase(&mut self, _: i32, _: &v1::MiningNotify) {}
}
impl dispatch::V2Hooks for Rec {
    fn setup_failed(&mut self, _: i32) { self.failed = true; }
    fn valid_notify(&mut self, _: i32) { self.notifies += 1; }
    fn extended_job(&mut self, pool: i32, job: ExtendedJob, clean: bool, size: u8, d: u32) {
        jobs::sv2_extended(pool, job, clean, size, MASK, d);
    }
}
struct V1<'a> {
    s: &'a Mutex<S1>, stats: Stats, cb: Coinbase, rec: Rec,
    tx: Socket, sent: bool, connected: usize,
}
impl c1::Hooks for V1<'_> {
    fn stop_requested(&mut self) -> bool { false }
    fn reconnect_requested(&mut self) -> bool { false }
    fn keepalive_enabled(&mut self) -> bool { false }
    fn connected(&mut self) { self.connected += 1; }
    fn setup_failed(&mut self) -> bool { self.rec.failed }
    fn dispatch(&mut self, line: &[u8]) {
        dispatch::dispatch_v1(&mut self.rec, self.s, &self.stats, &self.cb, 0, c"rzo-v1", line, 1);
        if self.rec.notifies == 1 && !self.sent {
            let j = jobs::build(0, 1, false, |d| d).expect("SV1 job");
            assert_eq!(j.job_id().to_bytes(), b"job-a");
            assert_eq!(j.extranonce2().to_bytes(), b"00000001");
            assert_eq!((j.pool_diff, j.version_mask), (1024, MASK));
            assert!(jobs::JOB_TABLES[0].store(j.clone(), 9));
            let version = rolled_header_version(j.version, j.version_mask, 0x2000);
            let bits = v1_submit_bits(j.version, version, jobs::v1_version_mask(0)).unwrap();
            for nonce in [NONCE, NONCE + 1] {
                assert!(c1::send_tracked(&mut self.tx, self.s, |s| s.submit_with_bits(
                    b"rzo.worker", j.job_id().to_bytes(), j.extranonce2().to_bytes(), j.ntime, nonce, bits)));
            }
            self.sent = true;
        }
    }
}
fn sv1() {
    jobs::invalidate(0);
    let (client, mut server) = sockets();
    let peer = thread::spawn(move || {
        let mut r = BufReader::new(server.try_clone().unwrap());
        for (i, method) in ["mining.subscribe", "mining.configure", "mining.authorize", "mining.suggest_difficulty"].iter().enumerate() {
            let msg = read_json(&mut r);
            assert_eq!(msg["method"], json!(method));
            assert_eq!(msg["id"], json!(i+1));
        }
        for v in [json!({"id":1,"result":[[["mining.notify","test"]],"08000002",4],"error":null}),
            json!({"id":2,"result":{"version-rolling":true,"version-rolling.mask":"1fffe000"},"error":null}),
            json!({"id":3,"result":true,"error":null}), json!({"id":4,"result":true,"error":null}),
            json!({"id":null,"method":"mining.set_difficulty","params":[1024]}),notify("job-a")] { write_json(&mut server,v); }
        for (i, nonce) in [NONCE, NONCE+1].iter().enumerate() {
            let msg = read_json(&mut r);
            assert_eq!(msg["method"], "mining.submit");
            assert_eq!(msg["id"], json!(5+i));
            assert_eq!(msg["params"], json!(["rzo.worker","job-a","00000001","66f00000",format!("{nonce:08x}"),"00002000"]));
        }
        for v in [json!({"id":5,"result":true,"error":null}),json!({"id":5,"result":true,"error":null}),
            json!({"id":999,"result":true,"error":null}),json!({"id":6,"result":false,"error":[23,"low difficulty",null]}),notify("job-b")] {write_json(&mut server,v);}
    });
    let s = Mutex::new(S1::default());
    let mut h = V1 { s:&s,stats:Stats::new(false,0,0),cb:Coinbase::default(),rec:Rec{first:true,..Rec::default()},tx:Socket(client.try_clone().unwrap()),sent:false,connected:0 };
    let setup = c1::Setup { device:b"Nexus",asic:b"BM1373",version:b"test",user:b"rzo.worker",password:b"x",difficulty:1024,extranonce_subscribe:false };
    let exit = c1::run(&mut Socket(client), &mut h, &setup, &s, &mut LineBuffer::default());
    peer.join().unwrap();
    assert_eq!(exit,c1::Exit::ReceiveFailed); // deliberate peer EOF
    assert_eq!((h.connected,h.rec.notifies,h.rec.failed),(1,2,false));
    assert_eq!((h.stats.summary().accepted,h.stats.summary().rejected),(1,1));
    assert!(jobs::JOB_TABLES[0].clone_job(9).is_none());
    assert_eq!(jobs::build(0,2,false,|d|d).unwrap().job_id().to_bytes(), b"job-b");
    println!("PASS SV1 TCP setup, BIP310, submit, duplicate/foreign IDs, clean_jobs and EOF");
}

// A plain-frame adapter, deliberately NOT a Noise implementation.
impl c2::FrameIo for Socket {
    fn wait_readable(&mut self, _: u32) -> c2::Readiness { c2::Readiness::Readable }
    fn send(&mut self, frame: &[u8]) -> bool { self.0.write_all(frame).is_ok() }
    fn recv(&mut self, buf: &mut [u8]) -> Option<p2::FrameHeader> {
        let mut raw = [0;6]; self.0.read_exact(&mut raw).ok()?;
        let h = p2::parse_frame_header(&raw);
        self.0.read_exact(buf.get_mut(..h.msg_length as usize)?).ok()?;
        Some(h)
    }
}
fn word(p:&[u8], at:usize)->u32 {u32::from_le_bytes(p[at..at+4].try_into().unwrap())}
fn peer_frame(s:&mut TcpStream)->(u16,u8,Vec<u8>) {
    let mut h=[0;6];s.read_exact(&mut h).unwrap();
    let n= h[3] as usize | ((h[4] as usize)<<8) | ((h[5] as usize)<<16);
    assert!(n<4096); let mut p=vec![0;n];s.read_exact(&mut p).unwrap();
    (u16::from_le_bytes([h[0],h[1]]),h[2],p)
}
fn send_frame(s:&mut TcpStream, ty:u8, payload:&[u8]) {
    let n=payload.len(); let channel=if ty==1 {0} else {0x80};
    s.write_all(&[0,channel,ty,n as u8,(n>>8) as u8,(n>>16) as u8]).unwrap();
    s.write_all(payload).unwrap();
}
fn words(xs:&[u32])->Vec<u8> {xs.iter().flat_map(|x|x.to_le_bytes()).collect()}
struct V2<'a>{s:&'a Mutex<S2>,stats:Stats,rec:Rec,tx:TcpStream,extended:bool,sent:bool,connected:usize}
impl c2::Hooks for V2<'_>{
    fn exit_requested(&mut self)->bool{false}
    fn connected(&mut self){self.connected+=1;}
    fn setup_failed(&mut self)->bool{self.rec.failed}
    fn drain_events(&mut self){
        dispatch::drain_v2(&mut self.rec,self.s,&self.stats,0,c"rzo-v2",0,1);
        if self.rec.notifies==1 && !self.sent {
            let j=jobs::build(0,1,false,|d|d).expect("SV2 activated job");
            assert_eq!(j.job_id().to_bytes(),b"42");
            assert_eq!(j.ntime,NTIME);
            assert_eq!(j.extranonce2().to_bytes(),if self.extended {&b"000000000001"[..]}else{&b""[..]});
            assert!(jobs::JOB_TABLES[0].store(j.clone(),9));
            let mut s=self.s.lock().unwrap();
            let bad=if self.extended {&b""[..]}else{&b"00"[..]};
            assert!(s.submit(b"42",bad,NTIME,NONCE,j.version).is_none());
            for nonce in [NONCE,NONCE+1] {
                let f=s.submit(j.job_id().to_bytes(),j.extranonce2().to_bytes(),j.ntime,nonce,j.version).unwrap();
                self.tx.write_all(&f).unwrap();
            }
            self.sent=true;
        }
    }
}
fn sv2(extended:bool){
    jobs::invalidate(0);
    let (client,mut server)=sockets();
    let peer=thread::spawn(move||{
        let (ext,ty,p)=peer_frame(&mut server);assert_eq!((ext,ty),(0,0));
        assert_eq!(&p[..5],&[0,2,0,2,0]);
        assert_eq!(word(&p,5),if extended{4}else{5});
        send_frame(&mut server,1,&[2,0,0,0,0,0]);
        let (_,ty,p)=peer_frame(&mut server);assert_eq!(ty,if extended{0x13}else{0x10});
        assert_eq!(word(&p,0),1);
        assert_eq!(&p[5..5+p[4] as usize],b"rzo.worker");
        let mut open=words(&[1,7]);let mut target=[0;32];target[27]=1;open.extend(target);
        if extended{open.extend(6u16.to_le_bytes());open.extend([2,0xaa,0xbb]);}else{open.push(0);}
        open.extend(0u32.to_le_bytes());send_frame(&mut server,if extended{0x14}else{0x11},&open);
        let mut job=words(&[7,42]);job.push(0);job.extend(0x20000000u32.to_le_bytes());
        if extended{job.extend([1,0,1,0,0x11,1,0,0x22]);}else{job.extend([0x11;32]);}
        send_frame(&mut server,if extended{0x1f}else{0x15},&job);
        let mut prev=words(&[7,42]);prev.extend([0xcd;32]);prev.extend(words(&[NTIME,0x1703a30c]));
        send_frame(&mut server,0x20,&prev);
        for (seq,nonce) in [NONCE,NONCE+1].iter().enumerate(){
            let (ext,ty,p)=peer_frame(&mut server);assert_eq!((ext,ty),(0x8000,if extended{0x1b}else{0x1a}));
            assert_eq!(&p[..24],&words(&[7,seq as u32,42,*nonce,NTIME,0x20000000]));
            assert_eq!(&p[24..],if extended{&[6,0,0,0,0,0,1][..]}else{&[][..]});
        }
        // Foreign-channel response must not affect statistics.
        for (id,count) in [(99,9),(7,1)]{let mut p=words(&[id,0,count]);p.extend(1u64.to_le_bytes());send_frame(&mut server,0x1c,&p);}
        let mut p=words(&[7,1]);p.push(3);p.extend(b"bad");send_frame(&mut server,0x1d,&p);
        let mut close=words(&[7]);close.push(0);send_frame(&mut server,0x18,&close);
    });
    let s=Mutex::new(S2::new(extended));
    let mut h=V2{s:&s,stats:Stats::new(false,0,0),rec:Rec::default(),tx:client.try_clone().unwrap(),extended,sent:false,connected:0};
    let setup=c2::Setup{host:b"localhost",port:3336,vendor:b"RZO",hw_version:b"Nexus",user:b"rzo.worker",extended};
    let exit=c2::run(&mut Socket(client),&mut h,&setup,&s);
    peer.join().unwrap();
    assert_eq!(exit,c2::Exit::ConnectionUnusable);
    assert_eq!((h.connected,h.rec.notifies,h.rec.failed),(1,1,true));
    assert_eq!((h.stats.summary().accepted,h.stats.summary().rejected),(1,1));
    assert!(jobs::JOB_TABLES[0].clone_job(9).is_none());
    assert!(jobs::build(0,2,false,|d|d).is_none());
    println!("PASS SV2 {} TCP plaintext setup, job activation, submit, foreign response and CloseChannel",if extended{"extended"}else{"standard"});
}

#[test]
fn rzo_stratum_tcp_acceptance(){
    // One sequential test: the firmware job tables are global.
    sv1();sv2(false);sv2(true);
    println!("RZO AP5.7d STRATUM LOOPBACK ACCEPTANCE PASSED");
}
