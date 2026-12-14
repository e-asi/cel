//! Cumulative, session-scoped credit. Only released receive custody grants
//! more space; duplicate grants are idempotent and never enlarge the window.
use super::Error;
#[derive(Clone,Debug)]
pub struct CreditConfig{pub frames:u64,pub bytes:u64}
impl Default for CreditConfig{fn default()->Self{Self{frames:64,bytes:4*1024*1024}}}
impl CreditConfig{
 pub fn validate(&self)->Result<(),String>{
  const MIN_CREDIT_BYTES: u64 = 1024 * 1024;
  if self.frames==0||self.bytes<MIN_CREDIT_BYTES{Err(format!("credit window requires >=1 frames and at least {MIN_CREDIT_BYTES} bytes"))}else{Ok(())}
 }
}
#[derive(Clone,Debug)]
pub struct BatchConfig{pub messages:usize,pub bytes:usize}
impl Default for BatchConfig{fn default()->Self{Self{messages:8,bytes:1024*1024}}}
impl BatchConfig{
 pub fn validate(&self)->Result<(),String>{
  const MIN_BATCH_BYTES: usize = 1024 * 1024;
  if !(1..=crate::transport::MAX_BATCH_MESSAGES).contains(&self.messages)||self.bytes<MIN_BATCH_BYTES{Err(format!("send batch requires 1..={} messages and at least {MIN_BATCH_BYTES} bytes",crate::transport::MAX_BATCH_MESSAGES))}else{Ok(())}
 }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) struct Grant{pub frames:u64,pub bytes:u64}
pub(super) struct Credit{
 window:Grant,
 pub tx_window:Option<Grant>,pub tx_grant:Grant,pub tx_spent:Grant,
 rx_spent:Grant,rx_released:Grant,rx_announced:Grant,
}
impl Credit{
 pub fn new(config:&CreditConfig)->Self{Self{window:Grant{frames:config.frames,bytes:config.bytes},tx_window:None,
  tx_grant:Grant{frames:0,bytes:0},tx_spent:Grant{frames:0,bytes:0},rx_spent:Grant{frames:0,bytes:0},rx_released:Grant{frames:0,bytes:0},rx_announced:Grant{frames:0,bytes:0}}}
 pub fn accept_grant(&mut self,grant:Grant)->Result<(),Error>{
  if let Some(window)=self.tx_window{
   if grant.frames<self.tx_grant.frames||grant.bytes<self.tx_grant.bytes
    || grant.frames>window.frames.checked_add(self.tx_spent.frames).ok_or(Error::Limit)?
    || grant.bytes>window.bytes.checked_add(self.tx_spent.bytes).ok_or(Error::Limit)?{return Err(Error::Protocol);}
  }else{
   CreditConfig{frames:grant.frames,bytes:grant.bytes}.validate().map_err(|_|Error::Protocol)?;
   self.tx_window=Some(grant);
  }
  self.tx_grant=grant;Ok(())
 }
 pub fn available(&self)->Grant{Grant{frames:self.tx_grant.frames-self.tx_spent.frames,bytes:self.tx_grant.bytes-self.tx_spent.bytes}}
 pub fn take_tx(&mut self,frames:u64,bytes:u64)->Result<bool,Error>{
  let available=self.available();if frames>available.frames||bytes>available.bytes{return Ok(false);}
  let next=Grant{frames:self.tx_spent.frames.checked_add(frames).ok_or(Error::Limit)?,bytes:self.tx_spent.bytes.checked_add(bytes).ok_or(Error::Limit)?};
  self.tx_spent=next;Ok(true)
 }
 pub fn refund_tx(&mut self,frames:u64,bytes:u64)->Result<(),Error>{
  let next=Grant{frames:self.tx_spent.frames.checked_sub(frames).ok_or(Error::Protocol)?,bytes:self.tx_spent.bytes.checked_sub(bytes).ok_or(Error::Protocol)?};
  if let Some(window)=self.tx_window{
   if self.tx_grant.frames>window.frames.checked_add(next.frames).ok_or(Error::Limit)?||self.tx_grant.bytes>window.bytes.checked_add(next.bytes).ok_or(Error::Limit)?{return Err(Error::Protocol);}
  }
  self.tx_spent=next;Ok(())
 }
 pub fn take_rx(&mut self,bytes:u64)->Result<(),Error>{
  // Data before the first bidirectional grant is not this protocol.
  if self.tx_window.is_none(){return Err(Error::Protocol);}
  let next=Grant{frames:self.rx_spent.frames.checked_add(1).ok_or(Error::Limit)?,bytes:self.rx_spent.bytes.checked_add(bytes).ok_or(Error::Limit)?};
  if next.frames>self.rx_announced.frames||next.bytes>self.rx_announced.bytes{return Err(Error::Protocol);}
  self.rx_spent=next;Ok(())
 }
 pub fn release_rx(&mut self,bytes:u64)->Result<(),Error>{
  let next=Grant{frames:self.rx_released.frames.checked_add(1).ok_or(Error::Limit)?,bytes:self.rx_released.bytes.checked_add(bytes).ok_or(Error::Limit)?};
  if next.frames>self.rx_spent.frames||next.bytes>self.rx_spent.bytes{return Err(Error::Protocol);}
  self.rx_released=next;Ok(())
 }
 pub fn announce(&mut self)->Result<Option<Grant>,Error>{
  if !self.needs_announce(){return Ok(None);}
  let next=Grant{frames:self.window.frames.checked_add(self.rx_released.frames).ok_or(Error::Limit)?,bytes:self.window.bytes.checked_add(self.rx_released.bytes).ok_or(Error::Limit)?};
  if next==self.rx_announced{Ok(None)}else{self.rx_announced=next;Ok(Some(next))}
 }
 pub fn needs_announce(&self)->bool{
  let Some(frames)=self.window.frames.checked_add(self.rx_released.frames)else{return true};
  let Some(bytes)=self.window.bytes.checked_add(self.rx_released.bytes)else{return true};
  if frames==self.rx_announced.frames&&bytes==self.rx_announced.bytes{return false;}
  if self.rx_announced.frames==0{return true;}
  // Cumulative grants can coalesce while the peer still has room. Once
  // frames run low, or the remaining bytes cannot fit the largest packet,
  // publish even one pending release: mixed-size traffic must not stall.
  frames-self.rx_announced.frames>=self.window.frames.div_ceil(2)
   ||bytes-self.rx_announced.bytes>=self.window.bytes.div_ceil(2)
   ||self.rx_announced.frames-self.rx_spent.frames<=self.window.frames/2
   ||self.rx_announced.bytes-self.rx_spent.bytes<=((super::wire::MAX_BODY+272)as u64).min(self.window.bytes/2)
   ||(self.rx_spent==self.rx_released&&bytes-self.rx_announced.bytes>=64*1024)
 }
 pub fn announced(&self)->Grant{self.rx_announced}
 pub fn in_flight(&self)->Grant{Grant{frames:self.rx_spent.frames-self.rx_released.frames,bytes:self.rx_spent.bytes-self.rx_released.bytes}}
}
#[cfg(test)]
mod tests{
 use super::*;
 fn credit()->Credit{Credit::new(&CreditConfig{frames:2,bytes:1024*1024})}
 #[test]fn custody_release_and_duplicate_grants(){
  let(mut a,mut b)=(credit(),credit());let ga=a.announce().unwrap().unwrap();let gb=b.announce().unwrap().unwrap();
  a.accept_grant(gb).unwrap();b.accept_grant(ga).unwrap();
  assert!(a.take_tx(2,500).unwrap());assert!(!a.take_tx(1,1).unwrap());
  b.take_rx(200).unwrap();b.take_rx(300).unwrap();assert_eq!(b.in_flight(),Grant{frames:2,bytes:500});assert!(b.take_rx(1).is_err());
  b.release_rx(200).unwrap();let grant=b.announce().unwrap().unwrap();a.accept_grant(grant).unwrap();a.accept_grant(grant).unwrap();
  assert_eq!(a.available(),Grant{frames:1,bytes:1024*1024-300});assert!(a.take_tx(1,100).unwrap());assert!(!a.take_tx(1,1).unwrap());
  assert!(a.accept_grant(Grant{frames:grant.frames+10,bytes:grant.bytes}).is_err());
  assert!(a.accept_grant(gb).is_err());
 }
 #[test]fn no_early_data_or_credit_from_another_session(){
  let mut a=credit();assert!(a.take_rx(1).is_err());assert!(!a.take_tx(1,1).unwrap());
  a.accept_grant(Grant{frames:2,bytes:1024*1024}).unwrap();
  assert!(a.accept_grant(Grant{frames:3,bytes:1024*1024}).is_err());
  assert!(a.take_tx(1,500).unwrap());a.refund_tx(1,500).unwrap();assert_eq!(a.available().frames,2);
  assert!(a.release_rx(1).is_err());
 }
 #[test]fn released_credit_coalesces_until_low_water_and_keeps_exact_window(){
  let mut c=Credit::new(&CreditConfig::default());let first=c.announce().unwrap().unwrap();c.accept_grant(first).unwrap();
  c.take_rx(100).unwrap();c.release_rx(100).unwrap();assert!(!c.needs_announce());assert_eq!(c.announce().unwrap(),None);
  // A pending small release must become publishable even if later incoming
  // messages are retained: exhaustion cannot depend on another Drop.
  for _ in 0..31{c.take_rx(100).unwrap();}
  assert!(c.needs_announce());let next=c.announce().unwrap().unwrap();
  assert_eq!(next,Grant{frames:first.frames+1,bytes:first.bytes+100});
  assert!(!c.needs_announce());assert_eq!(c.in_flight().frames,31);
 }
 #[test]fn mixed_large_messages_publish_small_releases_before_byte_stall(){
  let mut c=Credit::new(&CreditConfig{frames:64,bytes:1024*1024});let first=c.announce().unwrap().unwrap();c.accept_grant(first).unwrap();
  for size in [500_000,400_000,100]{c.take_rx(size).unwrap();}
  c.release_rx(100).unwrap();assert!(c.needs_announce());let next=c.announce().unwrap().unwrap();
  assert_eq!(next.bytes,first.bytes+100);assert_eq!(c.in_flight().bytes,900_000);
  c.release_rx(400_000).unwrap();assert!(c.needs_announce());
  assert_eq!(c.announce().unwrap().unwrap().bytes,first.bytes+400_100);
 }
}
