//! Policy boundaries only; no source service, discovery or full VM suite.
use super::*;
use cel_distributed::{NodeId,RemoteActor,node::{NodeName,NodeIdentity,DownReason},rpc::{MonitorEvent,MonitorReason,RemoteExit}};
#[test]
fn remote_link_policy_normal_trap_capacity_and_local_propagation(){
 let ast=celc_parser::parse("actor Idle { Ping():u64 -> return 1 . }").unwrap();
 let plan=Arc::new(Plan::compile(&ast,"Idle",1).unwrap());let image=Arc::new(CodeImage::new(1,[99;32],1,()));
 let mut vm=Vm::new(1,16).unwrap();let service=Service::attach(&vm,Config::default()).unwrap();
 let spawn=||service.spawn(Arc::clone(&plan),Arc::clone(&image),8).unwrap();
 let peer=NodeIdentity::new(NodeName::parse("remote@localhost").unwrap(),NodeId([9;16]),2).unwrap();
 let mut event=MonitorEvent{peer:peer.clone(),connection_id:10,target:Some(RemoteActor{slot:99,generation:1,owner:peer.id,owner_epoch:peer.incarnation}),
  address_kind:"export",reason:MonitorReason::Remote(RemoteExit::Normal),arrived:Instant::now()};
 let normal=spawn();assert!(!service.owner.remote_link_exit(normal.id(),&event,false));assert!(!normal.is_closed());
 event.reason=MonitorReason::Remote(RemoteExit::Failed);
 assert!(!service.owner.remote_link_exit(normal.id(),&event,false));assert!(normal.is_closed());
 let trapped=spawn();service.owner.trap_exit(trapped.id(),true).unwrap();
 assert!(service.owner.remote_link_exit(trapped.id(),&event,false));assert!(!trapped.is_closed());
 assert!(!service.owner.remote_link_exit(trapped.id(),&event,true));assert!(trapped.is_closed());
 let first=spawn();let second=spawn();service.owner.link(first.id(),second.id(),plan.contract().actor_type_id,false).unwrap();
 event.reason=MonitorReason::Node(DownReason::TransportLost);
 service.owner.remote_link_exit(first.id(),&event,false);service.maintain();
 assert!(first.is_closed()&&second.is_closed());vm.shutdown();
}
