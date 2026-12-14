//! Polled coordinator. Commit is irreversible; uncertainty never becomes abort.
use super::*;
use crate::{node::{NodeIdentity,NodeName},rpc::{Handle,Pending,Answer}};
use std::{collections::BTreeSet,time::{Duration,Instant}};
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum CoordinatorPhase{Draining,Preparing,Committing,Releasing,Released,Aborting,Aborted,InDoubt}
struct Member{identity:NodeIdentity,scope:String,last:Option<Reply>,pending:Option<Pending>,error:Option<String>}
pub struct Coordinator{node:Handle,transaction:Reference,release:[u8;32],members:Vec<Member>,phase:CoordinatorPhase,commit_decided:bool,deadline:Instant,timeout:Duration,drain_ms:u32}
impl Coordinator{
 pub fn new(node:Handle,participants:Vec<(NodeName,String)>,release:[u8;32],drain:Duration,request_timeout:Duration)->Result<Self,Error>{
  if participants.is_empty()||release==[0;32]||drain<Duration::from_millis(1)||drain>Duration::from_secs(60)||request_timeout<Duration::from_millis(1)||request_timeout>Duration::from_secs(60){return Err(Error::Limit);}
  let mut seen=BTreeSet::new();let mut members=vec![];
  for(peer,scope)in participants{
   if !seen.insert((peer.clone(),scope.clone()))||scope.is_empty(){return Err(Error::Protocol);}
   let info=node.peer_info(&peer).filter(|info|info.connected).ok_or(Error::PeerMissing)?;
   members.push(Member{identity:info.peer,scope,last:None,pending:None,error:None});
  }
  Ok(Self{node,transaction:Reference::fresh().map_err(|_|Error::Limit)?,release,members,phase:CoordinatorPhase::Draining,commit_decided:false,deadline:Instant::now()+drain+request_timeout,timeout:request_timeout,drain_ms:drain.as_millis().max(1) as u32})
 }
 pub fn transaction(&self)->Reference{self.transaction}
 pub fn phase(&self)->CoordinatorPhase{self.phase.clone()}
 pub fn commit_decided(&self)->bool{self.commit_decided}
 pub fn errors(&self)->Vec<(NodeName,String)>{self.members.iter().filter_map(|member|member.error.clone().map(|error|(member.identity.name.clone(),error))).collect()}
 pub fn abort(&mut self)->Result<(),Error>{if self.commit_decided{return Err(Error::Protocol);}
if self.phase!=CoordinatorPhase::Aborted{self.phase=CoordinatorPhase::Aborting;}Ok(())}
 pub fn poll(&mut self)->CoordinatorPhase{
  if matches!(self.phase,CoordinatorPhase::Released|CoordinatorPhase::Aborted){return self.phase();}
  let mut fenced=false;
  for member in &mut self.members{
   if let Some(pending)=&mut member.pending{
    match pending.poll(){
     Ok(Some(completion))=>{member.pending=None;match completion.into_result(){
      Ok(Answer::Release(reply))=>{member.error=None;if self.commit_decided&&matches!(reply.phase,Phase::InDoubt|Phase::Failed|Phase::Aborted){self.phase=CoordinatorPhase::InDoubt;}member.last=Some(reply);},
      Ok(Answer::Rejected(reason))=>{member.error=Some(reason);if self.commit_decided{self.phase=CoordinatorPhase::InDoubt}else{self.phase=CoordinatorPhase::Aborting}},
      other=>{member.error=Some(format!("release reply failed: {other:?}"));if self.commit_decided{self.phase=CoordinatorPhase::InDoubt;}},
     }},Ok(None)=>{},Err(error)=>{member.pending=None;member.error=Some(error.to_string());if self.commit_decided{self.phase=CoordinatorPhase::InDoubt;}},
    }
   }
   let same=self.node.peer_info(&member.identity.name).is_some_and(|info|info.peer.id==member.identity.id&&info.peer.incarnation==member.identity.incarnation);
   fenced|=!self.node.peer_info(&member.identity.name).is_some_and(|info|info.connected&&info.peer.id==member.identity.id&&info.peer.incarnation==member.identity.incarnation);
   if !same{member.pending=None;member.error=Some("participant incarnation changed; reconciliation required".into());self.phase=if self.commit_decided{CoordinatorPhase::InDoubt}else{CoordinatorPhase::Aborting};}
  }
  if !self.commit_decided&&Instant::now()>=self.deadline{self.phase=CoordinatorPhase::Aborting;}
  if matches!(self.phase,CoordinatorPhase::Draining|CoordinatorPhase::Preparing){
   if self.members.iter().any(|member|member.last.as_ref().is_some_and(|reply|matches!(reply.phase,Phase::Failed|Phase::Aborted|Phase::InDoubt))){self.phase=CoordinatorPhase::Aborting;}
   else if !fenced&&self.phase==CoordinatorPhase::Draining&&self.members.iter().all(|member|member.last.as_ref().is_some_and(|reply|reply.phase==Phase::Drained)){self.phase=CoordinatorPhase::Preparing;}
   else if !fenced&&self.phase==CoordinatorPhase::Preparing&&self.members.iter().all(|member|member.last.as_ref().is_some_and(|reply|reply.phase==Phase::Prepared)){self.commit_decided=true;self.phase=CoordinatorPhase::Committing;}
  }
  if !fenced&&self.commit_decided&&matches!(self.phase,CoordinatorPhase::Committing|CoordinatorPhase::InDoubt)&&self.members.iter().all(|member|member.last.as_ref().is_some_and(|reply|matches!(reply.phase,Phase::Committed|Phase::Released))){self.phase=CoordinatorPhase::Releasing;}
  if !fenced&&self.phase==CoordinatorPhase::Releasing&&self.members.iter().all(|member|member.last.as_ref().is_some_and(|reply|reply.phase==Phase::Released)){self.phase=CoordinatorPhase::Released;}
  if !fenced&&self.phase==CoordinatorPhase::Aborting&&self.members.iter().all(|member|member.last.as_ref().is_some_and(|reply|matches!(reply.phase,Phase::Aborted|Phase::Failed))){self.phase=CoordinatorPhase::Aborted;}
  for member in &mut self.members{
   if member.pending.is_some(){continue;}
   if !self.node.peer_info(&member.identity.name).is_some_and(|info|info.connected&&info.peer.id==member.identity.id&&info.peer.incarnation==member.identity.incarnation){continue;}
   let phase=member.last.as_ref().map(|reply|reply.phase);
   let action=match self.phase{
    CoordinatorPhase::Draining=>if phase.is_none(){Action::Drain}else{Action::Status},
    CoordinatorPhase::Preparing=>if phase==Some(Phase::Prepared){Action::Status}else{Action::Prepare},
    CoordinatorPhase::Committing|CoordinatorPhase::InDoubt=>if matches!(phase,Some(Phase::Committed|Phase::Released)){Action::Status}else{Action::Commit},
    CoordinatorPhase::Releasing=>Action::Release,CoordinatorPhase::Aborting=>Action::Abort,_=>continue,
   };
   let command=Command{transaction:self.transaction,release:self.release,action,drain_ms:if matches!(action,Action::Prepare|Action::Drain){self.drain_ms}else{0}};
   match self.node.release_command(&member.identity.name,&member.scope,command,self.timeout){Ok(pending)=>member.pending=Some(pending),Err(error)=>member.error=Some(error.to_string())}
  }self.phase()
 }
}
