use super::*;
fn catalog(version:u32)->Arc<Catalog>{
 let bump=if version==1{0}else{100};
 let source=format!("actor Counter{{state{{total:i64=0}} Add(value:i64):i64 -> state.total+=value+{bump},return state.total. async Hold(value:i64):i64 -> await std::time::sleep_ms(100),state.total+=value+{bump},return state.total.}}");
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(&source).unwrap()).unwrap();
 Arc::new(Catalog::compile(&ast,Arc::new(CodeImage::new(version as u64,[version as u8;32],version,()))).unwrap())
}
fn group(old:&Arc<Catalog>)->(Vm,Service,Arc<ScheduledActor>){
 let vm=Vm::new(1,32).unwrap();let service=Service::attach_local(&vm,Config{max_actors:8,..Default::default()},Arc::clone(old),8,None).unwrap();
 let root=service.spawn(Arc::clone(&old.plans()["Counter"]),old.image(),8).unwrap();(vm,service,root)
}
fn prepared(ticket:&mut CatalogUpgrade){let until=Instant::now()+Duration::from_secs(2);while ticket.poll_prepare()==ReleasePhase::Draining{assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(1));}assert_eq!(ticket.phase(),ReleasePhase::Prepared);}
fn reply(call:Call)->i64{match call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(){cel_schema::Value::I64(value)=>value,_=>panic!("integer reply")}}
#[test]
fn code_change_publication_keeps_queued_calls_frozen_until_release_and_rolls_back_the_group(){
 let old=catalog(1);
 let source=r#"actor Counter version 2 {
  state { balance: Option<i64> = None() }
  Add(value: i64): i64 ->
   n = case state.balance of Some(amount) -> amount; None -> 0 end,
   state.balance = Some(n + value + 100),
   n + value + 100.
  Hold(value: i64): i64 -> value.
  code_change(1, old) ->
   if old.total < 0 -> Err("negative balance"); _ -> Ok(State { balance: Some(old.total) }) end.
 }"#;
 let mut parsed=celc_parser::parse(source).unwrap();
 old.align_member_ids(&mut parsed);
 let ast=celc_actor::local_actor::prepare(&parsed).unwrap();
 let next=Arc::new(Catalog::compile(&ast,Arc::new(CodeImage::new(2,[2;32],2,()))).unwrap());
 let (mut vm,service,first)=group(&old);
 let (mut other_vm,other_service,second)=group(&old);
 let queue_release=||CatalogUpgrade::queue([&service,&other_service].into_iter().map(|service|CatalogUpdate{
  service:service.clone(),expected:Arc::clone(&old),next:Arc::clone(&next)
 }).collect(),Duration::from_secs(2)).unwrap();
 assert_eq!(reply(first.try_call(1,vec![Value::I64(20)]).unwrap()),20);
 assert_eq!(reply(second.try_call(1,vec![Value::I64(-1)]).unwrap()),-1);
 let before=(first.snapshot(),second.snapshot());
 let mut rejected=queue_release();
 assert!(matches!(rejected.poll_prepare(),ReleasePhase::Failed(Fault::InvalidPlan(reason)) if reason.contains("negative balance")));
 assert_eq!((first.snapshot(),second.snapshot()),before);
 assert_eq!(reply(second.try_call(1,vec![Value::I64(2)]).unwrap()),1);

 // Admit two turns without scheduling the runnable. This makes the
 // mailbox contents at the publication boundary deterministic.
 let mut queue=lock(&first.state);
 let queued=[1,2].map(|n|queue.core.try_call(1,vec![Value::I64(n)]).unwrap());
 drop(queue);
 let mut ticket=queue_release();
 prepared(&mut ticket);
 ticket.commit().unwrap();
 assert_eq!(first.pending(),2);
 assert!(queued.iter().all(|receiver| receiver.try_recv().is_err()));
 ticket.release().unwrap();
 let values=queued.map(|receiver|receiver.recv_timeout(Duration::from_secs(2)).unwrap().unwrap());
 assert_eq!(values,[cel_schema::Value::I64(121),cel_schema::Value::I64(223)]);
 service.shutdown();other_service.shutdown();vm.shutdown();other_vm.shutdown();
}
#[test]
fn frozen_online_control_cancellation_after_prepare_rejects_commit_without_partial_swap(){
 fn source(version:u32)->Arc<Catalog>{let ast=celc_actor::local_actor::prepare(&celc_parser::parse("actor Control{Run():u64 -> std::process::wait_shutdown(),return 1.}actor State{state{n:u64=7}Get():u64 -> return state.n.}").unwrap()).unwrap();Arc::new(Catalog::compile(&ast,Arc::new(CodeImage::new(version as u64,[version as u8;32],version,()))).unwrap())}
 let old=source(1);let next=source(2);let mut vm=Vm::new(1,32).unwrap();let service=Service::attach_local(&vm,Config{max_actors:8,service:Some(ServicePolicy{control_handlers:Default::default(),request_timeout:Duration::from_secs(1)}),..Default::default()},old.clone(),8,None).unwrap();
 let control=service.spawn(old.plans()["Control"].clone(),old.image(),8).unwrap();let state=service.spawn(old.plans()["State"].clone(),old.image(),8).unwrap();
 let call=control.try_call(1,vec![]).unwrap();let mut ticket=service.queue_catalog_upgrade(old.clone(),next,Duration::from_secs(2)).unwrap();prepared(&mut ticket);call.cancel();
 assert!(ticket.commit().is_err());assert_eq!(lock(&state.state).core.code_image().version,1);assert_eq!(lock(&control.state).core.code_image().version,1);ticket.abort().unwrap();assert!(service.publication_phase().is_none());
 service.shutdown();vm.shutdown();
}
#[test]
fn frozen_online_drain_timeout_wakes_ready_control_without_replaying_its_effects(){
 fn source(version:u32)->Arc<Catalog>{let ast=celc_actor::local_actor::prepare(&celc_parser::parse("actor Control{Run():u64 -> print(\"once\"),std::time::sleep_ms(30),return 9.}actor Work{Hold():u64 -> std::time::sleep_ms(200),return 1.}").unwrap()).unwrap();Arc::new(Catalog::compile(&ast,Arc::new(CodeImage::new(version as u64,[version as u8;32],version,()))).unwrap())}
 let old=source(1);let mut vm=Vm::new(1,32).unwrap();let service=Service::attach_local(&vm,Config{max_actors:8,service:Some(ServicePolicy{control_handlers:Default::default(),request_timeout:Duration::from_secs(1)}),..Default::default()},old.clone(),8,None).unwrap();
 let control=service.spawn(old.plans()["Control"].clone(),old.image(),8).unwrap();let work=service.spawn(old.plans()["Work"].clone(),old.image(),8).unwrap();
 let running=control.try_call(1,vec![]).unwrap();let held=work.try_call_with_options(1,vec![],Options::default()).unwrap();let until=Instant::now()+Duration::from_secs(1);while lock(&control.state).wait.is_none(){assert!(Instant::now()<until);std::thread::yield_now();}
 let mut ticket=service.queue_catalog_upgrade(old,source(2),Duration::from_millis(2)).unwrap();std::thread::sleep(Duration::from_millis(50));assert_eq!(ticket.poll_prepare(),ReleasePhase::Failed(Fault::DeadlineExceeded));
 assert_eq!(running.receiver().recv_timeout(Duration::from_secs(1)).unwrap().unwrap(),cel_schema::Value::U64(9));assert_eq!(String::from_utf8(running.report().output).unwrap().matches("once").count(),1);assert_eq!(lock(&control.state).core.code_image().version,1);
 assert!(held.receiver().recv_timeout(Duration::from_secs(1)).unwrap().is_ok());service.shutdown();vm.shutdown();
}
#[test]
fn frozen_recovery_terminal_receipts_release_candidates_and_keep_revisions_without_actors(){
 let old=catalog(1);let old_pin=Arc::downgrade(&old.image());let(mut vm,service,root)=group(&old);
 let rejected=catalog(2);let rejected_pin=Arc::downgrade(&rejected.image());
 let mut aborted=service.queue_catalog_upgrade(old.clone(),rejected.clone(),Duration::from_secs(1)).unwrap();
 assert!(aborted.revisions_for(&service).is_empty());prepared(&mut aborted);drop(rejected);aborted.abort().unwrap();assert!(rejected_pin.upgrade().is_none());
 let expired=catalog(2);let expired_pin=Arc::downgrade(&expired.image());
 let mut failed=service.queue_catalog_upgrade(old.clone(),expired.clone(),Duration::from_millis(1)).unwrap();drop(expired);std::thread::sleep(Duration::from_millis(3));
 assert_eq!(failed.poll_prepare(),ReleasePhase::Failed(Fault::DeadlineExceeded));assert!(expired_pin.upgrade().is_none());assert!(failed.revisions_for(&service).is_empty());
 let second=catalog(2);let second_pin=Arc::downgrade(&second.image());
 let mut applied=service.queue_catalog_upgrade(old.clone(),second.clone(),Duration::from_secs(1)).unwrap();prepared(&mut applied);drop(old);applied.commit().unwrap();assert!(old_pin.upgrade().is_none());applied.release().unwrap();
 assert_eq!(applied.revisions_for(&service).len(),1);assert_eq!(reply(root.try_call(1,vec![Value::I64(1)]).unwrap()),101);
 let third=catalog(3);let mut newer=service.queue_catalog_upgrade(second.clone(),third,Duration::from_secs(1)).unwrap();drop(second);prepared(&mut newer);newer.commit().unwrap();newer.release().unwrap();
 // Keep all four terminal receipts alive while checking their former pins.
 assert!(second_pin.upgrade().is_none());assert_eq!(applied.revisions_for(&service).len(),1);assert_eq!(newer.revisions_for(&service).len(),1);assert_eq!(aborted.phase(),ReleasePhase::Aborted);
 service.shutdown();vm.shutdown();
}
#[test]
fn coordinated_release_queues_two_vms_and_preserves_old_turns_until_explicit_release(){
 let old=catalog(1);let next=catalog(2);let(mut a,sa,ra)=group(&old);let(mut b,sb,rb)=group(&old);
 let waiting=ra.try_call_inline_with_options(2,vec![Value::I64(5)],Options::default()).unwrap();
 let mut ticket=CatalogUpgrade::queue(vec![CatalogUpdate{service:sa.clone(),expected:Arc::clone(&old),next:Arc::clone(&next)},CatalogUpdate{service:sb.clone(),expected:Arc::clone(&old),next:Arc::clone(&next)}],Duration::from_secs(2)).unwrap();
 assert!(ra.try_call(1,vec![Value::I64(999)]).is_err());assert!(sa.spawn(Arc::clone(&old.plans()["Counter"]),old.image(),8).is_err());
 assert!(!ticket.poll_drained().unwrap());assert_eq!(reply(waiting),5);
 let until=Instant::now()+Duration::from_secs(1);while !ticket.poll_drained().unwrap(){assert!(Instant::now()<until);std::thread::yield_now();}
 let descendant=rb.try_call_continuation_with_options(1,vec![Value::I64(7)],Options::default()).unwrap();
 assert_eq!(reply(descendant),7);prepared(&mut ticket);
 assert!(rb.try_call_continuation_with_options(1,vec![Value::I64(1)],Options::default()).is_err());
 assert_eq!(lock(&ra.state).core.code_image().version,1);assert_eq!(lock(&rb.state).core.code_image().version,1);
 ticket.commit().unwrap();let snapshot=(ra.snapshot(),rb.snapshot());ticket.commit().unwrap();assert_eq!((ra.snapshot(),rb.snapshot()),snapshot);
 assert!(ticket.abort().is_err());assert!(rb.try_call(1,vec![Value::I64(1)]).is_err());ticket.release().unwrap();ticket.release().unwrap();
 assert_eq!(reply(ra.try_call(1,vec![Value::I64(1)]).unwrap()),106);assert_eq!(reply(rb.try_call(1,vec![Value::I64(1)]).unwrap()),108);
 sa.shutdown();sb.shutdown();a.shutdown();b.shutdown();
}
#[test]
fn coordinated_release_deadline_aborts_candidate_without_cancelling_business_or_replacing_queue(){
 let old=catalog(1);let next=catalog(2);let(mut vm,service,root)=group(&old);
 let waiting=root.try_call_inline_with_options(2,vec![Value::I64(5)],Options::default()).unwrap();
 let mut ticket=service.queue_catalog_upgrade(Arc::clone(&old),Arc::clone(&next),Duration::from_millis(1)).unwrap();
 assert!(service.queue_catalog_upgrade(Arc::clone(&old),next,Duration::from_secs(1)).is_err());
 std::thread::sleep(Duration::from_millis(3));assert_eq!(ticket.poll_prepare(),ReleasePhase::Failed(Fault::DeadlineExceeded));
 let next=root.try_call(1,vec![Value::I64(1)]).unwrap();assert_eq!(reply(waiting),5);assert_eq!(reply(next),6);
 assert!(service.publication_phase().is_none());service.shutdown();vm.shutdown();
}
#[test]
fn coordinated_release_detects_prepared_member_loss_before_any_vm_swap_and_prepared_drop_stays_fenced(){
 let old=catalog(1);let next=catalog(2);let(mut a,sa,ra)=group(&old);let(mut b,sb,rb)=group(&old);
 let mut ticket=CatalogUpgrade::queue(vec![CatalogUpdate{service:sa.clone(),expected:Arc::clone(&old),next:Arc::clone(&next)},CatalogUpdate{service:sb.clone(),expected:Arc::clone(&old),next:Arc::clone(&next)}],Duration::from_secs(1)).unwrap();
 prepared(&mut ticket);rb.shutdown();assert!(ticket.commit().is_err());assert_eq!(lock(&ra.state).core.code_image().version,1);ticket.abort().unwrap();
 let mut held=sa.queue_catalog_upgrade(old,next,Duration::from_secs(1)).unwrap();prepared(&mut held);drop(held);
 assert!(matches!(sa.publication_phase(),Some((_,ReleasePhase::Prepared))));assert!(ra.try_call(1,vec![Value::I64(1)]).is_err());
 sa.shutdown();sb.shutdown();a.shutdown();b.shutdown();
}

#[test]
fn eager_request_state_is_committed_before_coordinated_upgrade(){
 let old=catalog(1);let next=catalog(2);let(mut vm,service,root)=group(&old);
 {
  let mut state=lock(&root.state);
  let outcome=state.core.try_run_local_sync(1,&[Value::I64(7)],&Options::default(),256).unwrap();
  assert!(matches!(outcome,crate::async_actor::SyncLocalOutcome::Completed(Ok(Some(Value::I64(7))))));
 }
 // No intervening host snapshot or queued call: publication must flush.
 let mut ticket=service.queue_catalog_upgrade(old,next,Duration::from_secs(2)).unwrap();
 prepared(&mut ticket);ticket.commit().unwrap();ticket.release().unwrap();
 assert_eq!(reply(root.try_call(1,vec![Value::I64(1)]).unwrap()),108);
 service.shutdown();vm.shutdown();
}
#[test]
fn eager_request_respects_caller_memory_limit_instead_of_target_default(){
 let old=catalog(1);let(mut vm,service,root)=group(&old);
 {
  let mut state=lock(&root.state);
  let outcome=state.core.try_run_local_sync(1,&[Value::I64(7)],&Options{max_memory_bytes:0,..Default::default()},256).unwrap();
  assert!(!matches!(outcome,crate::async_actor::SyncLocalOutcome::Completed(Ok(_))));
 }
 assert_eq!(reply(root.try_call(1,vec![Value::I64(1)]).unwrap()),1);
 service.shutdown();vm.shutdown();
}

#[test]
fn coordinated_upgrade_refreshes_new_direct_send_routes(){
 fn make(version:u32)->Arc<Catalog>{
  let extra=if version==1{""}else{" Deliver(target:ActorRef<Sink>):u64 -> send(target,Sink::Push(7)), return 1."};
  let source=format!("actor Sink{{state{{n:u64=0}} Push(v:u64) -> state.n+=v. Read():u64 -> return state.n.}} actor Sender{{Ping():u64 -> return 1.{extra}}}");
  let ast=celc_actor::local_actor::prepare(&celc_parser::parse(&source).unwrap()).unwrap();
  Arc::new(Catalog::compile(&ast,Arc::new(CodeImage::new(version as u64,[version as u8;32],version,()))).unwrap())
 }
 let old=make(1);let next=make(2);let mut vm=Vm::new(1,64).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:8,..Default::default()},old.clone(),8,None).unwrap();
 let sink=service.spawn(old.plans()["Sink"].clone(),old.image(),8).unwrap();
 let sender=service.spawn(old.plans()["Sender"].clone(),old.image(),8).unwrap();
 let mut ticket=service.queue_catalog_upgrade(old,next,Duration::from_secs(2)).unwrap();
 prepared(&mut ticket);ticket.commit().unwrap();ticket.release().unwrap();
 let target=Value::Record(vec![Value::U64(vm.instance_id()),Value::U64(sink.id())]);
 let call=sender.try_call(2,vec![target]).unwrap();
 assert_eq!(call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),cel_schema::Value::U64(1));
 let read=sink.try_call(2,vec![]).unwrap();
 assert_eq!(read.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),cel_schema::Value::U64(7));
 service.shutdown();vm.shutdown();
}


#[test]
fn member_history_survives_removal_of_highest_field_across_three_releases(){
 let v1=r#"actor Counter version 1 {
  state { low: i64 = 1, retired: i64 = 2 }
  Get(): i64 -> state.low.
 }"#;
 let v2=r#"actor Counter version 2 {
  state { low: i64 = 1 }
  Get(): i64 -> state.low.
  code_change(1, old) -> Ok(State { low: old.low }).
 }"#;
 let v3=r#"actor Counter version 3 {
  state { low: i64 = 1, added: i64 = 3 }
  Get(): i64 -> state.low.
 }"#;
 let first=Catalog::compile_code_change_source(celc_parser::parse(v1).unwrap(),None).unwrap();
 let second=Catalog::compile_code_change_source(celc_parser::parse(v2).unwrap(),Some(&first)).unwrap();
 first.check_code_change(&second,"Counter").unwrap();
 let third=Catalog::compile_code_change_source(celc_parser::parse(v3).unwrap(),Some(&second)).unwrap();
 let fields=&third.plans()["Counter"].contract().state;
 assert_eq!(fields.iter().find(|f|f.name=="low").unwrap().id,1);
 assert_eq!(fields.iter().find(|f|f.name=="added").unwrap().id,3);
 second.check_code_change(&third,"Counter").unwrap();
 let unaligned=Catalog::compile_code_change_source(celc_parser::parse(v3).unwrap(),None).unwrap();
 assert!(second.check_code_change(&unaligned,"Counter").is_err());
}
