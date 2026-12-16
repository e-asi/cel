//! Segmented Actor directory. IDs remain opaque monotonic identities; pages
//! do not change wire representation or allow an old ID to name a new Actor.
//! Sparse pages allocate only occupied entries. Dense pages use direct slots.
use arc_swap::ArcSwapOption;
use std::collections::HashMap;
use std::sync::{Arc,OnceLock,RwLock,atomic::{AtomicUsize,Ordering}};

const FAST_PAGE_SHIFT:usize=10;
const FAST_PAGE_SIZE:usize=1<<FAST_PAGE_SHIFT;
const FAST_PAGE_MASK:usize=FAST_PAGE_SIZE-1;
const FAST_PAGES:usize=256;
const FAST_SLOTS:u64=(FAST_PAGES*FAST_PAGE_SIZE) as u64;

const DEFAULT_SHARDS:usize=64;
const PAGE_SLOTS:usize=64;
#[cfg(test)]
const SHARDS:usize=DEFAULT_SHARDS;
const PROMOTE:usize=24;
const DEMOTE:usize=8;

enum Page<T>{
    One(u8,Arc<T>),
    Sparse(Vec<(u8,Arc<T>)>),
    Dense{slots:Box<[Option<Arc<T>>;PAGE_SLOTS]>,live:usize},
}
impl<T> Page<T>{
    fn get(&self,slot:u8)->Option<&Arc<T>>{
        match self{
            Self::One(index,value)=>(*index==slot).then_some(value),
            Self::Sparse(entries)=>entries.binary_search_by_key(&slot,|e|e.0).ok().map(|i|&entries[i].1),
            Self::Dense{slots,..}=>slots[slot as usize].as_ref(),
        }
    }
    fn insert(&mut self,slot:u8,value:Arc<T>)->Option<Arc<T>>{
        match self{
            Self::One(index,old) if *index==slot=>Some(std::mem::replace(old,value)),
            Self::One(index,old)=>{
                let mut entries=vec![(*index,Arc::clone(old)),(slot,value)];
                entries.sort_unstable_by_key(|e|e.0);
                *self=Self::Sparse(entries);
                None
            }
            Self::Sparse(entries)=>match entries.binary_search_by_key(&slot,|e|e.0){
                Ok(i)=>Some(std::mem::replace(&mut entries[i].1,value)),
                Err(i)=>{
                    entries.insert(i,(slot,value));
                    if entries.len()>=PROMOTE{
                        let live=entries.len();
                        let mut slots=Box::new(std::array::from_fn(|_|None));
                        for (i,value) in std::mem::take(entries){slots[i as usize]=Some(value);}
                        *self=Self::Dense{slots,live};
                    }
                    None
                }
            },
            Self::Dense{slots,live}=>{
                let old=slots[slot as usize].replace(value);
                if old.is_none(){*live+=1;}
                old
            }
        }
    }
    // Return (removed, page_empty). Shrink sparse pages after occupancy drops.
    fn remove(&mut self,slot:u8)->(Option<Arc<T>>,bool){
        match self{
            Self::One(index,value)=>{
                if *index!=slot{return (None,false);}
                (Some(Arc::clone(value)),true)
            }
            Self::Sparse(entries)=>{
                let Ok(i)=entries.binary_search_by_key(&slot,|e|e.0) else{return (None,false)};
                let removed=entries.remove(i).1;
                if entries.len()==1{
                    let (index,value)=entries.pop().unwrap();
                    *self=Self::One(index,value);
                }
                (Some(removed),false)
            }
            Self::Dense{slots,live}=>{
                let old=slots[slot as usize].take();
                if old.is_none(){return (None,false);}
                *live-=1;
                if *live<=DEMOTE{
                    let mut entries=Vec::with_capacity(*live);
                    for (index,value) in slots.iter_mut().enumerate(){
                        if let Some(value)=value.take(){entries.push((index as u8,value));}
                    }
                    if entries.len()==1{
                        let (index,value)=entries.pop().unwrap();
                        *self=Self::One(index,value);
                    }else{
                        *self=Self::Sparse(entries);
                    }
                }
                (old,false)
            }
        }
    }
}
#[repr(align(64))]
struct Shard<T>{pages:RwLock<HashMap<u64,Page<T>>>}

fn shards_for_workers(workers:usize)->usize{
    if workers<=1{1}else{workers.saturating_mul(4).next_power_of_two().clamp(16,256)}
}

pub(super) struct Directory<T>{
    shards:Box<[Shard<T>]>,
    shard_mask:usize,
    shard_shift:u32,
    count:AtomicUsize,
    fast_pages:Box<[OnceLock<Box<[ArcSwapOption<T>]>>]>,
}
impl<T> Default for Directory<T>{
    fn default()->Self{Self::with_shards(DEFAULT_SHARDS)}
}
impl<T> Directory<T>{
    pub(super) fn for_workers(workers:usize)->Self{Self::with_shards(shards_for_workers(workers))}
    fn with_shards(count:usize)->Self{
        let shard_count=count.max(1).next_power_of_two();
        let shards=(0..shard_count).map(|_|Shard{pages:RwLock::new(HashMap::new())}).collect::<Vec<_>>().into_boxed_slice();
        let fast_pages=(0..FAST_PAGES).map(|_|OnceLock::new()).collect::<Vec<_>>().into_boxed_slice();
        Self{shards,shard_mask:shard_count-1,shard_shift:shard_count.trailing_zeros(),count:AtomicUsize::new(0),fast_pages}
    }
    #[inline]
    fn fast_slot(&self,id:u64)->Option<&ArcSwapOption<T>>{
        if id>=FAST_SLOTS{return None;}
        let idx=id as usize;
        let page=self.fast_pages[idx>>FAST_PAGE_SHIFT].get()?;
        Some(&page[idx&FAST_PAGE_MASK])
    }
    #[inline]
    fn fast_insert(&self,id:u64,actor:&Arc<T>){
        if id>=FAST_SLOTS{return;}
        let idx=id as usize;
        let page=self.fast_pages[idx>>FAST_PAGE_SHIFT].get_or_init(||
            (0..FAST_PAGE_SIZE).map(|_|ArcSwapOption::empty()).collect::<Vec<_>>().into_boxed_slice()
        );
        page[idx&FAST_PAGE_MASK].store(Some(Arc::clone(actor)));
    }
    #[inline]
    fn fast_remove(&self,id:u64){
        if let Some(slot)=self.fast_slot(id){
            slot.store(None);
        }
    }
    #[inline]
    fn address(&self,id:u64)->(usize,u64,u8){
        // Stripe consecutive IDs over the shards, then group 64 local IDs
        // per page. No page allocation scales with the maximum ID.
        let local=id>>self.shard_shift;
        ((id as usize)&self.shard_mask,local/PAGE_SLOTS as u64,(local%PAGE_SLOTS as u64) as u8)
    }
    #[inline]
    fn reconstruct_id(&self,shard:usize,page:u64,slot:u8)->u64{
        ((page*PAGE_SLOTS as u64+u64::from(slot))<<self.shard_shift)|(shard as u64)
    }
    #[inline]
    pub(super) fn len(&self)->usize{self.count.load(Ordering::Acquire)}
    pub(super) fn try_insert_bounded(&self,id:u64,actor:Arc<T>,max:usize)->bool{
        if self.count.try_update(Ordering::AcqRel,Ordering::Acquire,|n|(n<max).then(||n+1)).is_err(){
            return false;
        }
        use std::collections::hash_map::Entry;
        self.fast_insert(id,&actor);
        let (shard,page,slot)=self.address(id);
        let old={
            let mut pages=self.shards[shard].pages.write().unwrap_or_else(|e|e.into_inner());
            match pages.entry(page){
                Entry::Vacant(entry)=>{entry.insert(Page::One(slot,actor));None}
                Entry::Occupied(mut entry)=>entry.get_mut().insert(slot,actor),
            }
        };
        if old.is_some(){self.count.fetch_sub(1,Ordering::AcqRel);}
        drop(old);
        true
    }
    pub(super) fn insert(&self,id:u64,actor:Arc<T>){
        use std::collections::hash_map::Entry;
        self.fast_insert(id,&actor);
        let (shard,page,slot)=self.address(id);
        let old={
            let mut pages=self.shards[shard].pages.write().unwrap_or_else(|e|e.into_inner());
            match pages.entry(page){
                Entry::Vacant(entry)=>{entry.insert(Page::One(slot,actor));None}
                Entry::Occupied(mut entry)=>entry.get_mut().insert(slot,actor),
            }
        };
        if old.is_none(){self.count.fetch_add(1,Ordering::AcqRel);}
        drop(old);
    }
    #[inline]
    pub(crate) fn with_slot<R>(&self,id:u64,f:impl FnOnce(Option<&T>)->R)->R{
        if id<FAST_SLOTS{
            if let Some(slot)=self.fast_slot(id){
                let guard=slot.load();
                return f(guard.as_deref());
            }
            return f(None);
        }
        let target=self.get(id);
        f(target.as_deref())
    }
    #[inline]
    pub(crate) fn get(&self,id:u64)->Option<Arc<T>>{
        if id<FAST_SLOTS{
            let slot=self.fast_slot(id)?;
            let guard=slot.load();
            return guard.as_ref().map(Arc::clone);
        }
        let (shard,page,slot)=self.address(id);
        let pages=self.shards[shard].pages.read().unwrap_or_else(|e|e.into_inner());
        pages.get(&page)?.get(slot).cloned()
    }
    #[inline]
    pub(super) fn contains_key(&self,id:u64)->bool{
        if id<FAST_SLOTS{
            return self.fast_slot(id).is_some_and(|slot|slot.load().is_some());
        }
        let (shard,page,slot)=self.address(id);
        let pages=self.shards[shard].pages.read().unwrap_or_else(|e|e.into_inner());
        pages.get(&page).is_some_and(|p|p.get(slot).is_some())
    }
    pub(super) fn remove_returning(&self,id:u64)->Option<Arc<T>>{
        self.fast_remove(id);
        let (shard,page,slot)=self.address(id);
        let removed={
            let mut pages=self.shards[shard].pages.write().unwrap_or_else(|e|e.into_inner());
            let entry=pages.get_mut(&page)?;
            let (removed,empty)=entry.remove(slot);
            if empty{pages.remove(&page);}
            removed
        };
        if removed.is_some(){self.count.fetch_sub(1,Ordering::AcqRel);}
        removed
    }
    #[cfg(test)]
    pub(super) fn remove(&self,id:u64){
        // Destruction can call back into VM code. Never do it under a shard lock.
        drop(self.remove_returning(id));
    }
    #[cfg(test)]
    pub(super) fn clear(&self){drop(self.clear_returning());}
    pub(super) fn clear_returning(&self)->Vec<Arc<T>>{
        let mut all=Vec::with_capacity(self.len());
        for shard in self.shards.iter(){
            let old=std::mem::take(&mut *shard.pages.write().unwrap_or_else(|e|e.into_inner()));
            for page in old.into_values(){
                match page{
                    Page::One(_,v)=>all.push(v),
                    Page::Sparse(entries)=>all.extend(entries.into_iter().map(|(_,v)|v)),
                    Page::Dense{slots,..}=>all.extend(slots.into_iter().flatten()),
                }
            }
        }
        for page in self.fast_pages.iter(){
            if let Some(slots)=page.get(){
                for slot in slots.iter(){slot.store(None);}
            }
        }
        self.count.store(0,Ordering::Release);
        all
    }
    pub(super) fn snapshot_values(&self)->Vec<Arc<T>>{
        let mut all=Vec::with_capacity(self.len());
        for shard in self.shards.iter(){
            let pages=shard.pages.read().unwrap_or_else(|e|e.into_inner());
            for page in pages.values(){
                match page{
                    Page::One(_,v)=>all.push(Arc::clone(v)),
                    Page::Sparse(entries)=>all.extend(entries.iter().map(|(_,v)|Arc::clone(v))),
                    Page::Dense{slots,..}=>all.extend(slots.iter().flatten().map(Arc::clone)),
                }
            }
        }
        all
    }
    pub(super) fn snapshot_entries_sorted(&self)->Vec<(u64,Arc<T>)>{
        let mut all=Vec::with_capacity(self.len());
        for (shard_idx,shard) in self.shards.iter().enumerate(){
            let pages=shard.pages.read().unwrap_or_else(|e|e.into_inner());
            for (&page_idx,page) in pages.iter(){
                match page{
                    Page::One(slot,v)=>all.push((self.reconstruct_id(shard_idx,page_idx,*slot),Arc::clone(v))),
                    Page::Sparse(entries)=>all.extend(entries.iter().map(|(slot,v)|(self.reconstruct_id(shard_idx,page_idx,*slot),Arc::clone(v)))),
                    Page::Dense{slots,..}=>{
                        for (slot,entry) in slots.iter().enumerate(){
                            if let Some(v)=entry{
                                all.push((self.reconstruct_id(shard_idx,page_idx,slot as u8),Arc::clone(v)));
                            }
                        }
                    }
                }
            }
        }
        all.sort_unstable_by_key(|(id,_)|*id);
        all
    }
    pub(super) fn snapshot_page(&self,after:Option<u64>,limit:usize)->Vec<(u64,Arc<T>)>{
        let mut all=Vec::new();
        for (shard_idx,shard) in self.shards.iter().enumerate(){
            let pages=shard.pages.read().unwrap_or_else(|e|e.into_inner());
            for (&page_idx,page) in pages.iter(){
                match page{
                    Page::One(slot,v)=>{
                        let id=self.reconstruct_id(shard_idx,page_idx,*slot);
                        if after.is_none_or(|a|id>a){all.push((id,Arc::clone(v)));}
                    }
                    Page::Sparse(entries)=>{
                        for (slot,v) in entries{
                            let id=self.reconstruct_id(shard_idx,page_idx,*slot);
                            if after.is_none_or(|a|id>a){all.push((id,Arc::clone(v)));}
                        }
                    }
                    Page::Dense{slots,..}=>{
                        for (slot,entry) in slots.iter().enumerate(){
                            if let Some(v)=entry{
                                let id=self.reconstruct_id(shard_idx,page_idx,slot as u8);
                                if after.is_none_or(|a|id>a){all.push((id,Arc::clone(v)));}
                            }
                        }
                    }
                }
            }
        }
        all.sort_unstable_by_key(|(id,_)|*id);
        all.truncate(limit);
        all
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn segmented_actor_directory_promotes_demotes_and_rejects_stale_ids(){
        let directory=Directory::<u64>::default();
        let base=SHARDS as u64*PAGE_SLOTS as u64*3+7;
        for slot in 0..PAGE_SLOTS{
            let id=base+slot as u64*SHARDS as u64;
            directory.insert(id,Arc::new(id));
        }
        let (shard,page,_)=directory.address(base);
        assert!(matches!(directory.shards[shard].pages.read().unwrap().get(&page),Some(Page::Dense{live,..}) if *live==PAGE_SLOTS));
        for slot in 0..PAGE_SLOTS{
            let id=base+slot as u64*SHARDS as u64;
            assert_eq!(directory.get(id).as_deref(),Some(&id));
        }
        let far=u64::MAX;
        directory.insert(far,Arc::new(far));
        directory.insert(base,Arc::new(11));
        assert_eq!(directory.get(base).as_deref(),Some(&11));
        for slot in 1..PAGE_SLOTS{
            let id=base+slot as u64*SHARDS as u64;
            directory.remove(id);
            assert!(directory.get(id).is_none());
        }
        assert!(matches!(directory.shards[shard].pages.read().unwrap().get(&page),Some(Page::One(..))));
        directory.remove(base);
        assert!(directory.shards[shard].pages.read().unwrap().get(&page).is_none());
        assert_eq!(directory.get(far).as_deref(),Some(&far));
        directory.clear();
        assert!(directory.get(far).is_none());
    }
    #[test]
    fn segmented_actor_directory_concurrent_reads_survive_page_mutation(){
        let directory=Arc::new(Directory::<u64>::default());
        directory.insert(1,Arc::new(9));
        std::thread::scope(|scope|{
            for _ in 0..4{
                let directory=Arc::clone(&directory);
                scope.spawn(move||{
                    for _ in 0..10_000{assert_eq!(directory.get(1).as_deref(),Some(&9));}
                });
            }
            for _ in 0..100{
                for i in 1..PAGE_SLOTS{
                    let id=1+i as u64*SHARDS as u64;
                    directory.insert(id,Arc::new(id));
                }
                for i in 1..PAGE_SLOTS{directory.remove(1+i as u64*SHARDS as u64);}
            }
        });
        assert_eq!(directory.get(1).as_deref(),Some(&9));
    }
}
