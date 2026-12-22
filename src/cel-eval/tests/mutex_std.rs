use cel_eval::{evaluate, Mode, Options};
use celc_mir::sum_layout::Value;

fn run(source: &str) {
    let result = evaluate(source, Mode::Program, Options::default())
        .unwrap_or_else(|errors| panic!("{errors:?}"));
    assert_eq!(result.outcome.error, None, "{:?}", result.outcome);
    assert_eq!(
        result.outcome.reply,
        Some(Value::Ok(Box::new(Value::Bool(true))))
    );
}

#[test]
fn mutex_deadlines_unlock_and_ownership_across_actor_turns() {
    run(r#"
        actor Worker {
            on Take(m:u64, ms:u64)->Result<bool,String>{
                return std_mutex:lock_timeout(m,ms);
            }
            on Close(m:u64)->Result<bool,String>{return std_mutex:close(m);}
            on Open()->Result<u64,String>{return std_mutex:new();}
        }
        fn main()->Result<bool,String> {
            m=std_mutex:new()?;
            worker=spawn(Worker);
            assert(std_mutex:try_lock(m)?);
            again=std_mutex:try_lock(m);
            assert(case again of Err(_) -> true; _ -> false end);
            denied=call(worker,Worker::Close(m));
            assert(case denied of Err(_) -> true; _ -> false end);
            short=call(worker,Worker::Take(m,5))?;
            assert(not short);
            pending=request(worker,Worker::Take(m,5000));
            std::time::sleep_ms(15);
            assert(std_mutex:unlock(m)?);
            acquired=receive(pending,Worker::Take,5000)?;
            assert(case acquired of Some(Ok(true)) -> true; _ -> false end);
            assert(std_mutex:lock_timeout(m,0)?);
            assert(std_mutex:unlock(m)?);
            assert(std_mutex:lock_timeout(m,86400001)?);
            assert(std_mutex:unlock(m)?);
            assert(std_mutex:close(m)?);
            assert(not std_mutex:close(m)?);
            retired=call(worker,Worker::Open())?;
            stop(worker,Worker);
            stale=std_mutex:try_lock(retired);
            return Ok(case stale of Err(_) -> true; _ -> false end);
        }
    "#);
}

#[test]
fn cancelling_a_parked_holder_releases_the_mutex_for_another_turn() {
    run(r#"
        actor Holder {
            on Hold(m:u64,ready:u64)->Result<bool,String> {
                assert(std_mutex:try_lock(m)?);
                assert(std_atomic:store_bool(ready,true)?);
                std::process::wait_shutdown();
                return Ok(true);
            }
        }
        fn main()->Result<bool,String> {
            m=std_mutex:new()?;
            ready=std_atomic:new_bool(false)?;
            holder=spawn(Holder);
            holding=request(holder,Holder::Hold(m,ready));
            seen=std_atomic:load_bool(ready)?;
            attempts:u64=0;
            while not seen andalso attempts<2000 {
                std::time::sleep_ms(1),
                seen=std_atomic:load_bool(ready)?,
                attempts+=1
            }
            assert(seen);
            assert(not std_mutex:try_lock(m)?);
            assert(cancel_request(holding));
            acquired=std_mutex:lock_timeout(m,2000)?;
            assert(acquired);
            assert(std_mutex:unlock(m)?);
            stop(holder,Holder);
            assert(std_atomic:close(ready)?);
            assert(std_mutex:close(m)?);
            return Ok(acquired);
        }
    "#);
}

#[test]
fn queued_waiters_observe_their_own_deadlines_and_owner_close() {
    run(r#"
        actor Worker {
            on Wait(m:u64, ms:u64)->Result<bool,String>{
                return std_mutex:lock_timeout(m,ms);
            }
        }
        fn main()->Result<bool,String> {
            m=std_mutex:new()?;
            assert(std_mutex:try_lock(m)?);
            first=spawn(Worker);
            second=spawn(Worker);
            pending=request(first,Worker::Wait(m,5000));
            std::time::sleep_ms(10);
            short=call(second,Worker::Wait(m,5))?;
            assert(not short);
            assert(std_mutex:close(m)?);
            reply=receive(pending,Worker::Wait,1000)?;
            stop(first,Worker);
            stop(second,Worker);
            return Ok(case reply of Some(Err(_)) -> true; _ -> false end);
        }
    "#);
}
