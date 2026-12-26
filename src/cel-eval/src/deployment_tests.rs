use crate::resident::{Plan,Config};
use std::{sync::mpsc,time::{Duration,Instant}};
use celc_mir::sum_layout::Value;
fn drain(source:&str,timeout:bool){
 let mut config=Config::default();config.runtime.shutdown_grace=Duration::from_millis(40);
 let process=config.runtime.process.clone();let mut session=Plan::compile(source,"Worker",config).unwrap().start().unwrap();let root=session.scheduled_root();
 let(sender,receiver)=mpsc::sync_channel(1);let thread=std::thread::spawn(move||{let result=session.request("Run()");sender.send((session,result)).unwrap();});
 let until=Instant::now()+Duration::from_secs(2);while root.pending()==0{assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(1));}process.request_shutdown();
 let(mut session,result)=receiver.recv_timeout(Duration::from_secs(2)).unwrap();let result=result.unwrap();
 if timeout{assert!(matches!(result.outcome.error,Some(cel_nested_vm::eval::Error::ShutdownTimeout)));assert_eq!(session.closed_reason(),Some("shutdown_timeout"));}
 else{assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::U64(9)));}
 let rejected=session.request("Run()").err().unwrap();assert!(rejected.iter().any(|error|error.code=="E_SHUTTING_DOWN"));session.shutdown();assert!(session.is_stopped());thread.join().unwrap();
}
#[test]
fn frozen_deploy_cooperative_resident_shutdown_drains_and_rejects_later_calls(){drain("actor Worker{Run():u64 -> std::process::wait_shutdown(),return 9.}",false);}
#[test]
fn frozen_deploy_resident_shutdown_deadline_cancels_parked_work(){drain("actor Worker{Run():u64 -> std::time::sleep_ms(60000),return 9.}",true);}
#[test]
fn frozen_deploy_resident_diagnostics_check_only_validates_without_starting(){
 let mut config=Config::default();config.runtime.check_only=true;config.runtime.service_status_interval=Some(Duration::from_millis(100));
 assert!(Plan::compile("actor Worker{Run() -> {}.}","Worker",config.clone()).unwrap().check_only());
 config.runtime.shutdown_grace=Duration::ZERO;assert!(Plan::compile("actor Worker{Run() -> {}.}","Worker",config).is_err());
}
