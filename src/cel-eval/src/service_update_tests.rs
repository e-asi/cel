use super::*;
use std::{fs,io::{Read,Write},net::{TcpListener,TcpStream},path::PathBuf};
use cel_nested_vm::{owned_async,scheduled_actor::Config};
const PUBLICATION_WAIT:Duration=Duration::from_secs(25);
fn root()->PathBuf{PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()}
fn signed(source:&str,key:&ed25519_dalek::SigningKey,counter:u64)->Vec<u8>{
 let entries=crate::spawn::build_bytecode_bundle_entries(&[("src/main.cer",source)],Some(b"CEL-SOURCE-SPAWN-1\nhttp|src/main.cer|Server|1|Run|io|-\n")).unwrap();
 let bundle=cel_arb::Bundle{manifest:vec![],target:crate::spawn::TARGET.into(),abi_major:crate::spawn::ABI_MAJOR,entries};cel_arb::sign(&bundle,key,"publisher",counter).unwrap()
}
fn request(address:&str,method:&str,target:&str,body:&str)->String{
 let until=Instant::now()+Duration::from_secs(3);let mut socket=loop{match TcpStream::connect(address){Ok(socket)=>break socket,Err(e)=>{assert!(Instant::now()<until,"connect: {e}");std::thread::sleep(Duration::from_millis(5));}}};
 socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();write!(socket,"{method} {target} HTTP/1.1\r\nHost: update\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
 let mut text=String::new();socket.read_to_string(&mut text).unwrap();assert!(text.starts_with("HTTP/1.1 200"),"{text}");text
}
fn event(watch:&mut Watch,service:&Service,current:&mut Prepared)->Result<crate::resident::Publication>{
 let mut until=Instant::now()+PUBLICATION_WAIT;
 loop {
  let was_pending=watch.pending.is_some();
  if let Some(event)=watch.poll(service,current){return event;}
  // poll() builds native code synchronously before installing the drain fence.
  if !was_pending && watch.pending.is_some(){until=Instant::now()+PUBLICATION_WAIT;}
  assert!(Instant::now()<until,"update stalled at {:?}, local {:?}, I/O {:?}",service.publication_phase(),service.local_stats(),service.io_stats());
  std::thread::sleep(Duration::from_millis(1));
 }
}
fn exercise(native:bool){
 let workspace=root();let name=if native{"native"}else{"managed"};let relative=PathBuf::from(format!(".tmp-frozen-online-http/{}-{name}",std::process::id()));let directory=workspace.join(&relative);fs::create_dir_all(&directory).unwrap();struct DirGuard(PathBuf);impl Drop for DirGuard{fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}let _dir_guard=DirGuard(workspace.join(".tmp-frozen-online-http"));
 let port=TcpListener::bind("127.0.0.1:0").unwrap();let address=port.local_addr().unwrap();drop(port);
 // The partially received body spans the whole publication and native build.
 // Use the example service's supported 60 s request window for the native cold build.
 let request_ms=if native{60_000}else{(PUBLICATION_WAIT+Duration::from_secs(5)).as_millis()};
 fs::write(directory.join("service.conf"),format!("[server]\nhost=127.0.0.1\nport={}\ntls=false\n[service]\nworkers=2\nrequest_ms={request_ms}\nwrite_ms=1000\n",address.port())).unwrap();
 let key=ed25519_dalek::SigningKey::from_bytes(&[91;32]);let keyfile=directory.join("publisher.pub");let bundle=directory.join("next.arb");fs::write(&keyfile,key.verifying_key().as_bytes()).unwrap();fs::write(&bundle,b"invalid").unwrap();
 let update=crate::spawn::Options{bundles:vec![bundle.clone()],trusted:vec![("publisher".into(),keyfile)],allow:["http".into()].into_iter().collect(),..Default::default()};
 let mut runtime=Runtime{io:Some(cel_nested_vm::std_io::Config{root:workspace.clone(),..Default::default()}),service:Some(crate::ServiceConfig{control_handlers:vec!["Server::Run".into(),"Worker::Run".into()],request_timeout:Duration::from_secs(2)}),service_update:Some(update),..Default::default()};
 runtime.process=cel_nested_vm::process::Context::new(vec![relative.join("service.conf").to_string_lossy().replace('\\',"/")],Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
 let source=include_str!("../../../examples/http-service/main.cer");
 let ast=celc_project::link_standard_imports(celc_parser::parse(source).unwrap()).unwrap();let mut current=crate::asynchronous::prepare_image(ast,crate::Mode::Program,"main",&runtime,Arc::new(cel_code_lifetime::CodeImage::new(1,[0;32],1,()))).unwrap();let old_pin=Arc::downgrade(&current.image);
 let mut vm=cel_runtime::Vm::new(1,256).unwrap();let service=Service::attach_local(&vm,Config{process:runtime.process.clone(),service:current.service.clone(),max_actors:64,frame:owned_async::Options{shared:Some(Arc::new(owned_async::SharedBudget::service_control(1024*1024))),..Default::default()},..Default::default()},current.catalog.as_ref().unwrap().clone(),64,runtime.io.clone()).unwrap();
 let main=service.spawn(current.plan.clone(),current.image.clone(),1).unwrap();let running=main.try_call(current.handler,vec![]).unwrap();let mut watch=Watch::new(&runtime,&Options::default()).unwrap().unwrap();let address=address.to_string();
 assert!(request(&address,"PUT","/record",r#"{"name":"preserved"}"#).contains("preserved"));assert!(event(&mut watch,&service,&mut current).is_err());assert_eq!(current.image.version,1);
 let changed=source.replace("count += 1;","count += 2;").replace("count+=1;","count+=2;");assert_ne!(changed,source);fs::write(&bundle,signed(&changed,&key,2)).unwrap();let errors=event(&mut watch,&service,&mut current).err().unwrap();assert!(errors.iter().any(|e|e.message.contains("control executable changed")),"{errors:?}");assert_eq!(current.image.version,1);assert!(request(&address,"GET","/record","").contains("preserved"));
 let next=source.replace("requests: u64 = 0","requests: u64 = 0, published: u64 = 2").replace("requests:u64=0","requests:u64=0,published:u64=2").replace("\"ok\"=>json:bool(true)","\"ok\"=>json:bool(true),\"version\"=>json:uint(state.published)");assert_ne!(next,source);
 let mut partial=TcpStream::connect(&address).unwrap();partial.set_read_timeout(Some(Duration::from_secs(3))).unwrap();partial.write_all(b"POST /echo HTTP/1.1\r\nHost: update\r\nConnection: close\r\nContent-Length: 5\r\n\r\nhe").unwrap();
 fs::write(&bundle,signed(&next,&key,2)).unwrap();let report=event(&mut watch,&service,&mut current).unwrap();assert_eq!(report.release_counter,2);assert_eq!(current.image.state_schema,2);
 partial.write_all(b"llo").unwrap();let mut echoed=String::new();partial.read_to_string(&mut echoed).unwrap();assert!(echoed.ends_with("hello"),"{echoed}");
 assert!(request(&address,"GET","/health","").contains("\"version\":2"));assert!(request(&address,"GET","/record","").contains("preserved"));
 let until=Instant::now()+Duration::from_secs(2);while old_pin.upgrade().is_some(){assert!(Instant::now()<until,"old service code stayed pinned");std::thread::sleep(Duration::from_millis(1));}
 if native{for entry in fs::read_dir(directory.join("native")).unwrap(){let p=entry.unwrap().path();if p.extension()==Some(std::ffi::OsStr::new("dll")){fs::remove_file(p).expect("old native module stayed loaded");}}}
 assert!(request(&address,"POST","/shutdown","").contains("shutting down"));assert!(running.receiver().recv_timeout(Duration::from_secs(3)).unwrap().is_ok());
 service.shutdown();vm.shutdown();drop(TcpListener::bind(&address).unwrap());
 fs::write(directory.join("summary.json"),format!("{{\"backend\":\"{name}\",\"signatureRejected\":true,\"changedControlRejected\":true,\"partialBodyPreserved\":true,\"recordMigrated\":true,\"newBusinessCode\":true,\"oldCodeReleased\":true,\"portReleased\":true,\"benchmarks\":false,\"fullTests\":false}}\n")).unwrap();
}
#[test]fn frozen_online_http_managed_signed_update_preserves_state_and_waits(){exercise(false);}
