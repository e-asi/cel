use super::*;
use std::time::Duration;
fn source(bump:i64,new:bool)->String{
 let(label,items,lookup,blob,document)=if new{("wrong","vec_from([9])","#{9=>9}","<<9>>","Document{title:\"wrong\",bytes:<<9>>}")}
 else{("kept","vec_from([1,2])","#{1=>10}","<<0,255>>","Document{title:\"document\",bytes:<<4,5>>}")};
 let extra=if new{", added:String=\"new field\""}else{""};
 format!(r#"struct Document{{title:String,bytes:Binary}}
 async hold():i64 -> return 0.
 actor Store{{state{{
  label:String="{label}", items:Vec<i64>={items},
  lookup:Map<i64,i64>={lookup}, blob:Binary={blob},
  total:i64=0, document:Document={document}{extra}
 }} async Add(value:i64):i64 ->
  _token=await hold(), state.total+=value+{bump}, return state.total.
 }}"#)
}
fn plan(bump:i64,version:u32)->Arc<Plan>{
 Arc::new(Plan::compile_external(&celc_parser::parse(&source(bump,version>1)).unwrap(),"Store",version,&["hold"]).unwrap())
}
fn image(version:u64)->Arc<CodeImage>{Arc::new(CodeImage::new(version,[version as u8;32],version as u32,()))}
fn waiting(actor:&mut Actor)->AwaitTicket{
 for _ in 0..1000{match actor.poll(8){Poll::Yielded=>{},Poll::Awaiting(ticket)=>{assert_eq!(actor.take_request().unwrap().callee,"hold");return ticket},other=>panic!("{other:?}")}}
 panic!("missing await")
}
fn finish(actor:&mut Actor){for _ in 0..1000{match actor.poll(8){Poll::Yielded=>{},Poll::Finished{committed:true,..}=>return,other=>panic!("{other:?}")}}panic!("missing completion")}

#[test]
fn deferred_upgrade_keeps_old_frame_then_migrates_owned_state_before_queued_work(){
 let old_image=image(1);let old_pin=Arc::downgrade(&old_image);
 let mut actor=Actor::new(plan(0,1),old_image,8,owned_async::Options::default()).unwrap();
 let(_,original)=actor.snapshot();
 let first=actor.try_call(1,vec![Value::I64(5)]).unwrap();let second=actor.try_call(1,vec![Value::I64(7)]).unwrap();
 let old_ticket=waiting(&mut actor);let next=plan(100,2);
 let upgrade=actor.request_upgrade(Arc::clone(&next),image(2)).unwrap();
 assert_eq!(upgrade.status(),UpgradeStatus::Pending);assert_eq!(actor.code_image().version,1);assert!(old_pin.upgrade().is_some());
 actor.resume(old_ticket,Some(Value::I64(0))).unwrap();finish(&mut actor);
 assert_eq!(first.recv_timeout(Duration::from_secs(1)).unwrap().unwrap(),WireValue::I64(5));
 let new_ticket=waiting(&mut actor);assert_eq!(new_ticket.code_version(),2);assert_eq!(upgrade.status(),UpgradeStatus::Applied{revision:2});assert!(old_pin.upgrade().is_none());
 let(_,migrated)=actor.snapshot();let(WireValue::Record(before),WireValue::Record(after))=(&original,&migrated)else{panic!("record")};
 for id in [1,2,3,4,6]{assert_eq!(before[&id],after[&id]);}
 assert_eq!(after[&5],WireValue::I64(5));assert_eq!(next.contract().read_state_field(&migrated,7).unwrap(),Value::Text("new field".into()));
 assert!(actor.resume(old_ticket,Some(Value::I64(0))).is_err());
 actor.resume(new_ticket,Some(Value::I64(0))).unwrap();finish(&mut actor);
 assert_eq!(second.recv_timeout(Duration::from_secs(1)).unwrap().unwrap(),WireValue::I64(112));
}

#[test]
fn deferred_upgrade_rejects_incompatibility_is_bounded_and_cancels_without_replay(){
 let mut actor=Actor::new(plan(0,1),image(1),8,owned_async::Options::default()).unwrap();
 let call=actor.try_call(1,vec![Value::I64(1)]).unwrap();waiting(&mut actor);
 let bad=source(100,true).replace("label:String=\"wrong\"","label:Binary=<<1>>");
 let bad=Arc::new(Plan::compile_external(&celc_parser::parse(&bad).unwrap(),"Store",2,&["hold"]).unwrap());
 assert!(actor.request_upgrade(bad,image(2)).is_err());assert_eq!(actor.code_image().version,1);
 assert!(actor.request_upgrade(plan(100,2),image(1)).is_err());
 let next_image=image(2);let next_pin=Arc::downgrade(&next_image);
 let upgrade=actor.request_upgrade(plan(100,2),next_image).unwrap();
 assert!(actor.request_upgrade(plan(200,3),image(3)).is_err());
 assert!(actor.cancel_upgrade(&upgrade));assert_eq!(upgrade.status(),UpgradeStatus::Failed(Fault::Cancelled));assert!(next_pin.upgrade().is_none());
 let queued=actor.request_upgrade(plan(100,2),image(2)).unwrap();actor.shutdown();
 assert_eq!(queued.status(),UpgradeStatus::Failed(Fault::Cancelled));assert!(matches!(call.recv_timeout(Duration::from_secs(1)).unwrap(),Err(Fault::Cancelled)));
}

#[test]
fn deferred_upgrade_is_applied_by_scheduler_even_without_a_following_message(){
 use crate::scheduled_actor::{Service,Config};
 let mut vm=cel_runtime::Vm::new(1,32).unwrap();let service=Service::attach(&vm,Config::default()).unwrap();
 let actor=service.spawn(plan(0,1),image(1),8).unwrap();
 let first=actor.try_call(1,vec![Value::I64(5)]).unwrap();
 let effect=|actor:&crate::scheduled_actor::ScheduledActor|{let until=Instant::now()+Duration::from_secs(2);loop{if let Some(effect)=actor.take_effect(){break effect}assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(1));}};
 let mut old=effect(&actor);assert!(old.begin_submission());
 let upgrade=actor.request_upgrade(plan(100,2),image(2)).unwrap();assert_eq!(upgrade.status(),UpgradeStatus::Pending);
 old.encode_result(Some(Value::I64(0))).ok().unwrap().try_deliver().ok().unwrap();
 assert_eq!(first.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::I64(5));
 let until=Instant::now()+Duration::from_secs(2);while upgrade.status()==UpgradeStatus::Pending{assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(1));}
 assert!(matches!(upgrade.status(),UpgradeStatus::Applied{..}));
 let second=actor.try_call(1,vec![Value::I64(7)]).unwrap();let mut new=effect(&actor);assert_eq!(new.request().ticket.code_version(),2);assert!(new.begin_submission());
 new.encode_result(Some(Value::I64(0))).ok().unwrap().try_deliver().ok().unwrap();
 assert_eq!(second.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::I64(112));
 let cancelled=actor.try_call(1,vec![Value::I64(999)]).unwrap();let mut stale=effect(&actor);
 let next=actor.request_upgrade(plan(200,3),image(3)).unwrap();assert_eq!(next.status(),UpgradeStatus::Pending);
 cancelled.cancel();assert!(matches!(next.status(),UpgradeStatus::Applied{..}));assert!(!stale.begin_submission());
 assert!(matches!(cancelled.receiver().recv_timeout(Duration::from_secs(2)).unwrap(),Err(Fault::Cancelled)));
 service.shutdown();vm.shutdown();
}
