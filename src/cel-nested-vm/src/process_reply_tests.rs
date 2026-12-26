use super::*;
use cel_scheduler::Scheduler;
use celc_async_mir::builtins;

struct Noop;
impl Runnable for Noop {
 fn run(&self,_budget:usize)->bool{false}
}

struct Fixture{
 context:crate::process::Context,
 waits:Arc<WaitRegistry>,
 reply_bytes:usize,
 _scheduler:Scheduler,
}

impl Fixture{
 fn new()->Self{
  let scheduler=Scheduler::new(1,8);
  let reply_bytes=value_wire::encode(&ValueShape::U64,&Value::U64(0)).unwrap().len();
  let waits=Arc::new(WaitRegistry::with_reply_budget(scheduler.handle(),8,reply_bytes).unwrap());
  Self{context:Default::default(),waits,reply_bytes,_scheduler:scheduler}
 }

 fn register(&self,id:u128,deadline:Option<Instant>)->WaitTicket{
  let image=Arc::new(CodeImage::new(1,[0;32],1,()));
  self.waits.register(WaitSource::Rpc(id),image,Arc::new(Noop),deadline).unwrap()
 }

 fn effect(&self,id:u128,callee:&str,deadline:Option<Instant>)->Effect{
  let text=if callee==builtins::MONOTONIC_MS{
   format!("async entry():u64 -> return await {callee}().")
  }else{
   format!("async entry() -> await {callee}().")
  };
  let ast=celc_parser::parse(&text).unwrap();
  let plan=Arc::new(celc_async_mir::owned::lower(&ast,"entry").unwrap());
  let image=Arc::new(CodeImage::new(1,[0;32],1,()));
  let mut frame=crate::owned_async::Frame::new(image,plan,&[],Options::default()).unwrap();
  assert!(matches!(frame.poll(64),crate::owned_async::Poll::Awaiting(_)));
  let request=frame.take_request().unwrap();
  let ticket=self.register(id,deadline);
  assert!(self.waits.claim_rpc_effect(ticket,id));
  Effect{request,partial_write:None,waits:Arc::clone(&self.waits),ticket,id,
   submitted:false,options:Options::default(),owner:Weak::new(),scope:Weak::new(),
   created:Instant::now(),cached_deadline:deadline,operation_deadline:None}
 }

 fn clock(&self,id:u128,deadline:Option<Instant>)->Effect{
  self.effect(id,builtins::MONOTONIC_MS,deadline)
 }

 fn fill_reply_budget(&self)->WaitTicket{
  let ticket=self.register(1,None);
  self.waits.complete_rpc(1,vec![0;self.reply_bytes]).unwrap();
  ticket
 }

 fn take_clock(&self,ticket:WaitTicket){
  let WaitEvent::Rpc(bytes)=self.waits.take_ready(ticket).unwrap().event else{panic!("expected clock reply")};
  assert!(matches!(value_wire::decode(&ValueShape::U64,&bytes),Ok(Value::U64(_))));
 }
}

#[test]
fn clock_publishes_before_poll_even_with_a_parked_shutdown_wait(){
 let fixture=Fixture::new();
 let parked=fixture.effect(2,builtins::WAIT_SHUTDOWN,None);
 let parked_ticket=parked.ticket;
 fixture.context.submit(parked).unwrap();
 let clock=fixture.clock(3,None);
 let ticket=clock.ticket;
 fixture.context.submit(clock).unwrap();
 fixture.take_clock(ticket);
 fixture.context.poll();
 assert!(fixture.waits.take_ready(ticket).is_none());
 assert!(fixture.waits.is_pending(parked_ticket));
}

#[test]
fn clock_retries_full_reply_budget_without_bypassing_queued_replies(){
 let fixture=Fixture::new();
 let occupied=fixture.fill_reply_budget();
 let clock=fixture.clock(2,None);
 let first=clock.ticket;
 fixture.context.submit(clock).unwrap();
 assert!(fixture.waits.is_pending(first));
 fixture.waits.take_ready(occupied).unwrap();

 let clock=fixture.clock(3,None);
 let second=clock.ticket;
 fixture.context.submit(clock).unwrap();
 assert!(fixture.waits.is_pending(second));
 fixture.context.poll();
 fixture.take_clock(first);
 assert!(fixture.waits.is_pending(second));
 fixture.context.poll();
 fixture.take_clock(second);
 assert_eq!(fixture.waits.stats().registered,0);
}

#[test]
fn expired_clock_claim_cannot_publish_a_value(){
 let fixture=Fixture::new();
 let deadline=Instant::now()+Duration::from_secs(30);
 let clock=fixture.clock(2,Some(deadline));
 let ticket=clock.ticket;
 assert_eq!(fixture.waits.expire_due(deadline,8),1);
 assert_eq!(fixture.context.submit(clock),Err(Fault::Cancelled));
 assert_eq!(fixture.waits.take_ready(ticket).unwrap().event,WaitEvent::Deadline);
}

#[test]
fn cancellation_and_deadline_win_against_queued_clock_replies(){
 let fixture=Fixture::new();
 let occupied=fixture.fill_reply_budget();
 let cancelled=fixture.clock(2,None);
 let cancelled_ticket=cancelled.ticket;
 fixture.context.submit(cancelled).unwrap();
 let deadline=Instant::now()+Duration::from_secs(30);
 let expiring=fixture.clock(3,Some(deadline));
 let expiring_ticket=expiring.ticket;
 fixture.context.submit(expiring).unwrap();
 fixture.waits.cancel(cancelled_ticket).unwrap();
 assert_eq!(fixture.waits.expire_due(deadline,8),1);
 fixture.waits.take_ready(occupied).unwrap();
 fixture.context.poll();
 assert_eq!(fixture.waits.take_ready(cancelled_ticket).unwrap().event,WaitEvent::Cancelled);
 assert_eq!(fixture.waits.take_ready(expiring_ticket).unwrap().event,WaitEvent::Deadline);
 assert_eq!(fixture.waits.stats().registered,0);
}
