use cel_eval::{evaluate, Mode, Options};
use celc_mir::sum_layout::Value;

fn assert_success(source: &str) {
    let execution = evaluate(source, Mode::Program, Options::default())
        .unwrap_or_else(|errors| panic!("{errors:?}"));
    assert_eq!(execution.outcome.error, None, "{:?}", execution.outcome);
    assert_eq!(
        execution.outcome.reply,
        Some(Value::Ok(Box::new(Value::Bool(true))))
    );
}

#[test]
fn atomic_cells_share_an_identity_across_actor_messages() {
    assert_success(
        r#"
        actor Worker {
            on Claim(flag: u64) -> Result<bool, String> {
                return std_atomic:compare_exchange_bool(flag, false, true);
            }
            on Count(counter: u64) -> Result<bool, String> {
                i: u64 = 0;
                while i < 8 {
                    std_atomic:fetch_add_u64(counter, 1)?,
                    i = i + 1
                }
                return Ok(true);
            }
        }
        fn main() -> Result<bool, String> {
            flag = std_atomic:new_bool(false)?;
            counter = std_atomic:new_u64(8)?;
            a = spawn(Worker);
            b = spawn(Worker);
            first = call(a, Worker::Claim(flag))?;
            second = call(b, Worker::Claim(flag))?;
            assert(first andalso not second);
            one = request(a, Worker::Count(counter));
            two = request(b, Worker::Count(counter));
            reply1: Option<Result<bool, String>> = receive(one, Worker::Count, 5000)?;
            reply2: Option<Result<bool, String>> = receive(two, Worker::Count, 5000)?;
            assert(case reply1 of Some(Ok(true)) -> true; _ -> false end);
            assert(case reply2 of Some(Ok(true)) -> true; _ -> false end);
            total = std_atomic:load_u64(counter)?;
            assert(total == 24);
            stop(a, Worker);
            stop(b, Worker);
            std_atomic:close(flag)?;
            return std_atomic:close(counter);
        }
    "#,
    );
}

#[test]
fn atomic_checked_math_runtime_type_and_owner_lifetime() {
    assert_success(
        r#"
        actor Maker {
            on Create() -> Result<u64, String> { return std_atomic:new_i64(-3); }
        }
        fn main() -> Result<bool, String> {
            maker = spawn(Maker);
            id = call(maker, Maker::Create())?;
            old = std_atomic:fetch_sub_i64(id, -4)?;
            assert(old == -3);
            current = std_atomic:exchange_i64(id, 9223372036854775807)?;
            assert(current == 1);
            overflow = std_atomic:fetch_add_i64(id, 1);
            assert(case overflow of Err(_) -> true; _ -> false end);
            after = std_atomic:load_i64(id)?;
            assert(after == 9223372036854775807);
            wrong = std_atomic:load_bool(id);
            assert(case wrong of Err(_) -> true; _ -> false end);
            denied = std_atomic:close(id);
            assert(case denied of Err(_) -> true; _ -> false end);
            stop(maker, Maker);
            stale = std_atomic:load_i64(id);
            return Ok(case stale of Err(_) -> true; _ -> false end);
        }
    "#,
    );
}
