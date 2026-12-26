//! Actor-visible atomic scalars and contiguous atomic arrays.
//! The resource registry enforces handle lifetime.
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::SeqCst};
use celc_mir::sum_layout::{max_container_items, max_heap_bytes, Value};

pub(crate) enum Atomic {
    Bool(AtomicBool),
    Signed(AtomicI64),
    Unsigned(AtomicU64),
    SignedArray(Box<[AtomicI64]>),
    UnsignedArray(Box<[AtomicU64]>),
}

#[derive(Clone, Copy)]
pub(crate) enum AtomicU64Op {
    Load,
    Store,
    FetchAdd,
}

impl AtomicU64Op {
    pub(crate) fn from_callee(callee: &str) -> Option<Self> {
        match callee {
            "std::atomic::load_u64" => Some(Self::Load),
            "std::atomic::store_u64" => Some(Self::Store),
            "std::atomic::fetch_add_u64" => Some(Self::FetchAdd),
            _ => None,
        }
    }
}

fn validate_array_size(size: u64) -> Result<usize, String> {
    let len = usize::try_from(size).map_err(|_| "atomic array size overflow".to_string())?;
    let bytes = len
        .checked_mul(std::mem::size_of::<u64>())
        .ok_or_else(|| "atomic array byte size overflow".to_string())?;
    if len > max_container_items() || bytes > max_heap_bytes() {
        return Err("atomic array size exceeds container/heap quota".into());
    }
    Ok(len)
}

pub(super) fn create(op: &str, args: &[Value]) -> Result<Atomic, String> {
    match (op, args) {
        ("new_bool", [Value::Bool(initial)]) => Ok(Atomic::Bool(AtomicBool::new(*initial))),
        ("new_i64", [Value::I64(initial)]) => Ok(Atomic::Signed(AtomicI64::new(*initial))),
        ("new_u64", [Value::U64(initial)]) => Ok(Atomic::Unsigned(AtomicU64::new(*initial))),
        ("new_i64_array", [Value::U64(size)]) => {
            let len = validate_array_size(*size)?;
            let mut vec = Vec::new();
            vec.try_reserve_exact(len)
                .map_err(|_| "atomic array allocation failed".to_string())?;
            vec.resize_with(len, || AtomicI64::new(0));
            Ok(Atomic::SignedArray(vec.into_boxed_slice()))
        }
        ("new_u64_array", [Value::U64(size)]) => {
            let len = validate_array_size(*size)?;
            let mut vec = Vec::new();
            vec.try_reserve_exact(len)
                .map_err(|_| "atomic array allocation failed".to_string())?;
            vec.resize_with(len, || AtomicU64::new(0));
            Ok(Atomic::UnsignedArray(vec.into_boxed_slice()))
        }
        _ => Err("invalid atomic constructor or initial value".into()),
    }
}

impl Atomic {
    #[inline]
    pub(super) fn unsigned_cell(&self) -> Option<&AtomicU64> {
        match self {
            Self::Unsigned(cell) => Some(cell),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn unsigned_cell_ptr(&self) -> Option<*const u64> {
        self.unsigned_cell()
            .map(|cell| cell as *const AtomicU64 as *const u64)
    }

    #[inline]
    pub(crate) fn unsigned_array_slice(&self) -> Option<&[AtomicU64]> {
        match self {
            Self::UnsignedArray(arr) => Some(arr),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn unsigned_array_ptr_len(&self) -> Option<(*const u64, usize)> {
        self.unsigned_array_slice()
            .map(|arr| (arr.as_ptr() as *const u64, arr.len()))
    }

    #[inline]
    pub(crate) fn execute_u64(&self, op: AtomicU64Op, arg: u64) -> Result<u64, String> {
        let Some(cell) = self.unsigned_cell() else {
            return Err("atomic operation does not match the cell type or arguments".into());
        };
        match op {
            AtomicU64Op::Load => Ok(cell.load(SeqCst)),
            AtomicU64Op::Store => {
                cell.store(arg, SeqCst);
                Ok(1)
            }
            AtomicU64Op::FetchAdd => cell
                .try_update(SeqCst, SeqCst, |n| n.checked_add(arg))
                .map_err(|_| "atomic u64 addition overflow".into()),
        }
    }

    #[inline]
    pub(crate) fn execute_array_u64(
        &self,
        op: AtomicU64Op,
        index: u64,
        arg: u64,
    ) -> Result<u64, String> {
        let Some(arr) = self.unsigned_array_slice() else {
            return Err("atomic operation does not match the cell type or arguments".into());
        };
        let idx = usize::try_from(index)
            .ok()
            .filter(|&i| i < arr.len())
            .ok_or_else(|| "atomic array index out of bounds".to_string())?;
        let cell = &arr[idx];
        match op {
            AtomicU64Op::Load => Ok(cell.load(SeqCst)),
            AtomicU64Op::Store => {
                cell.store(arg, SeqCst);
                Ok(1)
            }
            AtomicU64Op::FetchAdd => cell
                .try_update(SeqCst, SeqCst, |n| n.checked_add(arg))
                .map_err(|_| "atomic u64 addition overflow".into()),
        }
    }

    pub(super) fn execute(&self, op: &str, args: &[Value]) -> Result<Value, String> {
        use Value::{Bool, I64, U64};
        let idx_of = |idx: u64, len: usize| -> Result<usize, String> {
            usize::try_from(idx)
                .ok()
                .filter(|&i| i < len)
                .ok_or_else(|| "atomic array index out of bounds".into())
        };
        Ok(match (self, op, args) {
            (Self::Bool(cell), "load_bool", []) => Bool(cell.load(SeqCst)),
            (Self::Signed(cell), "load_i64", []) => I64(cell.load(SeqCst)),
            (Self::Unsigned(_), "load_u64", []) => U64(self.execute_u64(AtomicU64Op::Load, 0)?),
            (Self::Bool(cell), "store_bool", [Bool(value)]) => {
                cell.store(*value, SeqCst);
                Bool(true)
            }
            (Self::Signed(cell), "store_i64", [I64(value)]) => {
                cell.store(*value, SeqCst);
                Bool(true)
            }
            (Self::Unsigned(_), "store_u64", [U64(value)]) => {
                Bool(self.execute_u64(AtomicU64Op::Store, *value)? != 0)
            }
            (Self::Bool(cell), "exchange_bool", [Bool(value)]) => Bool(cell.swap(*value, SeqCst)),
            (Self::Signed(cell), "exchange_i64", [I64(value)]) => I64(cell.swap(*value, SeqCst)),
            (Self::Unsigned(_), "exchange_u64", [U64(value)]) => {
                U64(self.unsigned_cell().unwrap().swap(*value, SeqCst))
            }
            (Self::Bool(cell), "compare_exchange_bool", [Bool(expected), Bool(value)]) => Bool(
                cell.compare_exchange(*expected, *value, SeqCst, SeqCst)
                    .is_ok(),
            ),
            (Self::Signed(cell), "compare_exchange_i64", [I64(expected), I64(value)]) => Bool(
                cell.compare_exchange(*expected, *value, SeqCst, SeqCst)
                    .is_ok(),
            ),
            (Self::Unsigned(_), "compare_exchange_u64", [U64(expected), U64(value)]) => Bool(
                self.unsigned_cell()
                    .unwrap()
                    .compare_exchange(*expected, *value, SeqCst, SeqCst)
                    .is_ok(),
            ),
            (Self::Signed(cell), "fetch_add_i64", [I64(delta)]) => I64(cell
                .try_update(SeqCst, SeqCst, |n| n.checked_add(*delta))
                .map_err(|_| "atomic i64 addition overflow")?),
            (Self::Signed(cell), "fetch_sub_i64", [I64(delta)]) => I64(cell
                .try_update(SeqCst, SeqCst, |n| n.checked_sub(*delta))
                .map_err(|_| "atomic i64 subtraction overflow")?),
            (Self::Unsigned(_), "fetch_add_u64", [U64(delta)]) => {
                U64(self.execute_u64(AtomicU64Op::FetchAdd, *delta)?)
            }
            (Self::Unsigned(_), "fetch_sub_u64", [U64(delta)]) => U64(self
                .unsigned_cell()
                .unwrap()
                .try_update(SeqCst, SeqCst, |n| n.checked_sub(*delta))
                .map_err(|_| "atomic u64 subtraction underflow")?),

            (Self::UnsignedArray(arr), "array_len", []) => U64(arr.len() as u64),
            (Self::SignedArray(arr), "array_len", []) => U64(arr.len() as u64),
            (Self::UnsignedArray(_), "array_load_u64", [U64(index)]) => {
                U64(self.execute_array_u64(AtomicU64Op::Load, *index, 0)?)
            }
            (Self::UnsignedArray(_), "array_store_u64", [U64(index), U64(value)]) => {
                Bool(self.execute_array_u64(AtomicU64Op::Store, *index, *value)? != 0)
            }
            (Self::UnsignedArray(arr), "array_exchange_u64", [U64(index), U64(value)]) => {
                U64(arr[idx_of(*index, arr.len())?].swap(*value, SeqCst))
            }
            (
                Self::UnsignedArray(arr),
                "array_compare_exchange_u64",
                [U64(index), U64(expected), U64(value)],
            ) => Bool(
                arr[idx_of(*index, arr.len())?]
                    .compare_exchange(*expected, *value, SeqCst, SeqCst)
                    .is_ok(),
            ),
            (Self::UnsignedArray(_), "array_fetch_add_u64", [U64(index), U64(delta)]) => {
                U64(self.execute_array_u64(AtomicU64Op::FetchAdd, *index, *delta)?)
            }
            (Self::UnsignedArray(arr), "array_fetch_sub_u64", [U64(index), U64(delta)]) => U64(
                arr[idx_of(*index, arr.len())?]
                    .try_update(SeqCst, SeqCst, |n| n.checked_sub(*delta))
                    .map_err(|_| "atomic u64 subtraction underflow")?,
            ),
            (Self::SignedArray(arr), "array_load_i64", [U64(index)]) => {
                I64(arr[idx_of(*index, arr.len())?].load(SeqCst))
            }
            (Self::SignedArray(arr), "array_store_i64", [U64(index), I64(value)]) => {
                arr[idx_of(*index, arr.len())?].store(*value, SeqCst);
                Bool(true)
            }
            (Self::SignedArray(arr), "array_exchange_i64", [U64(index), I64(value)]) => {
                I64(arr[idx_of(*index, arr.len())?].swap(*value, SeqCst))
            }
            (
                Self::SignedArray(arr),
                "array_compare_exchange_i64",
                [U64(index), I64(expected), I64(value)],
            ) => Bool(
                arr[idx_of(*index, arr.len())?]
                    .compare_exchange(*expected, *value, SeqCst, SeqCst)
                    .is_ok(),
            ),
            (Self::SignedArray(arr), "array_fetch_add_i64", [U64(index), I64(delta)]) => I64(
                arr[idx_of(*index, arr.len())?]
                    .try_update(SeqCst, SeqCst, |n| n.checked_add(*delta))
                    .map_err(|_| "atomic i64 addition overflow")?,
            ),
            (Self::SignedArray(arr), "array_fetch_sub_i64", [U64(index), I64(delta)]) => I64(
                arr[idx_of(*index, arr.len())?]
                    .try_update(SeqCst, SeqCst, |n| n.checked_sub(*delta))
                    .map_err(|_| "atomic i64 subtraction overflow")?,
            ),
            _ => return Err("atomic operation does not match the cell type or arguments".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use Value::{Bool, I64, U64};

    #[test]
    fn atomic_load_store_exchange_and_compare_exchange_for_each_scalar() {
        for (suffix, first, second) in [
            ("bool", Bool(false), Bool(true)),
            ("i64", I64(i64::MIN), I64(i64::MAX)),
            ("u64", U64(u64::MAX), U64(0)),
        ] {
            let cell = create(&format!("new_{suffix}"), std::slice::from_ref(&first)).unwrap();
            let load = format!("load_{suffix}");
            let store = format!("store_{suffix}");
            let swap = format!("exchange_{suffix}");
            let cas = format!("compare_exchange_{suffix}");
            assert_eq!(cell.execute(&load, &[]), Ok(first.clone()));
            assert_eq!(
                cell.execute(&store, std::slice::from_ref(&second)),
                Ok(Bool(true))
            );
            assert_eq!(
                cell.execute(&cas, &[first.clone(), first.clone()]),
                Ok(Bool(false))
            );
            assert_eq!(
                cell.execute(&cas, &[second.clone(), first.clone()]),
                Ok(Bool(true))
            );
            assert_eq!(
                cell.execute(&swap, std::slice::from_ref(&second)),
                Ok(first)
            );
            assert_eq!(cell.execute(&load, &[]), Ok(second));
        }
    }

    #[test]
    fn atomic_array_supports_large_contiguous_slots_and_bounds_checks() {
        let arr = create("new_u64_array", &[U64(16_384)]).unwrap();
        assert_eq!(arr.execute("array_len", &[]), Ok(U64(16_384)));
        assert_eq!(arr.execute("array_store_u64", &[U64(0), U64(41)]), Ok(Bool(true)));
        assert_eq!(arr.execute("array_fetch_add_u64", &[U64(0), U64(1)]), Ok(U64(41)));
        assert_eq!(arr.execute("array_load_u64", &[U64(0)]), Ok(U64(42)));
        assert_eq!(arr.execute("array_store_u64", &[U64(16_383), U64(99)]), Ok(Bool(true)));
        assert_eq!(arr.execute("array_load_u64", &[U64(16_383)]), Ok(U64(99)));
        assert!(arr.execute("array_load_u64", &[U64(16_384)]).is_err());
    }

    #[test]
    fn atomic_fetch_returns_each_prior_value_once_under_contention() {
        let counter = create("new_i64", &[I64(-2000)]).unwrap();
        let barrier = Barrier::new(4);
        let mut results = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        (0..1000)
                            .map(|_| {
                                let I64(old) = counter.execute("fetch_add_i64", &[I64(1)]).unwrap()
                                else {
                                    panic!("expected i64")
                                };
                                old
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        results.sort_unstable();
        assert_eq!(results, (-2000..2000).collect::<Vec<_>>());
        assert_eq!(counter.execute("load_i64", &[]), Ok(I64(2000)));
    }

    #[test]
    fn atomic_checked_math_preserves_bounds_and_signed_deltas() {
        let signed = create("new_i64", &[I64(i64::MAX)]).unwrap();
        assert!(signed.execute("fetch_add_i64", &[I64(1)]).is_err());
        assert_eq!(
            signed.execute("exchange_i64", &[I64(i64::MIN)]),
            Ok(I64(i64::MAX))
        );
        assert!(signed.execute("fetch_sub_i64", &[I64(1)]).is_err());
        assert_eq!(
            signed.execute("fetch_sub_i64", &[I64(-1)]),
            Ok(I64(i64::MIN))
        );
        assert_eq!(signed.execute("load_i64", &[]), Ok(I64(i64::MIN + 1)));
        let unsigned = create("new_u64", &[U64(u64::MAX)]).unwrap();
        assert!(unsigned.execute("fetch_add_u64", &[U64(1)]).is_err());
        assert_eq!(
            unsigned.execute("exchange_u64", &[U64(0)]),
            Ok(U64(u64::MAX))
        );
        assert!(unsigned.execute("fetch_sub_u64", &[U64(1)]).is_err());
        assert_eq!(unsigned.execute("load_u64", &[]), Ok(U64(0)));
    }

    #[test]
    fn atomic_bool_compare_exchange_has_one_winner_and_rejects_wrong_types() {
        let flag = create("new_bool", &[Bool(false)]).unwrap();
        let barrier = Barrier::new(8);
        let wins = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        flag.execute("compare_exchange_bool", &[Bool(false), Bool(true)])
                            .unwrap()
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .filter(|v| *v == Bool(true))
                .count()
        });
        assert_eq!(wins, 1);
        assert!(flag.execute("store_u64", &[U64(0)]).is_err());
        assert!(flag.execute("store_bool", &[U64(0)]).is_err());
        assert_eq!(flag.execute("load_bool", &[]), Ok(Bool(true)));
    }
}
