//! The decode work (W) and holding (H) allowances of one document's inline extraction.
//!
//! [`with_budget`] opens both on the calling thread; every parser stage that runs on that thread
//! reads them. W is spent by produced bytes and never returned. H is what the extraction owns at
//! one time: a [`Held`] charges its bytes before its owner allocates them and returns them when it
//! is dropped, so H follows ownership, not a running total. The first overrun is remembered: from
//! then on every charge and spend fails, so a stage that swallowed the error cannot keep
//! allocating, and [`with_budget`] reports it to the one caller that turns it into a rejection.
//! Without an open allowance every call succeeds and nothing is counted.

use std::cell::Cell;
use std::collections::TryReserveError;

/// Which allowance ran out first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overrun {
    /// Decoded bytes produced past the work allowance.
    Work,
    /// Bytes owned at one time past the holding allowance.
    Holding,
}

impl std::fmt::Display for Overrun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Work => "the document's decoded bytes exceed its work allowance",
            Self::Holding => "the document's held bytes exceed its holding allowance",
        })
    }
}

impl std::error::Error for Overrun {}

#[derive(Clone, Copy)]
struct Budget {
    id: u64,
    work: Option<u64>,
    holding: Option<u64>,
    overrun: Option<Overrun>,
}

thread_local! {
    static BUDGET: Cell<Option<Budget>> = const { Cell::new(None) };
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
}

fn current() -> Option<Budget> {
    BUDGET.with(Cell::get)
}

fn store(budget: Budget) {
    BUDGET.with(|cell| cell.set(Some(budget)));
}

/// Run `run` with `work` decoded bytes and `holding` held bytes allowed (`None` leaves that one
/// uncounted), and return the first overrun, if any.
pub fn with_budget<T>(work: Option<u64>, holding: Option<u64>, run: impl FnOnce() -> T) -> (T, Option<Overrun>) {
    struct Restore(Option<Budget>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BUDGET.with(|cell| cell.set(self.0));
        }
    }
    let id = NEXT_ID.with(|next| {
        let id = next.get();
        next.set(id + 1);
        id
    });
    let _restore = Restore(BUDGET.with(|cell| {
        cell.replace(Some(Budget {
            id,
            work,
            holding,
            overrun: None,
        }))
    }));
    let value = run();
    let overrun = current().and_then(|budget| budget.overrun);
    (value, overrun)
}

/// Fails once the open allowance has been overrun.
pub fn check() -> Result<(), Overrun> {
    match current().and_then(|budget| budget.overrun) {
        Some(overrun) => Err(overrun),
        None => Ok(()),
    }
}

/// Record `kind` as an overrun of the open allowance and return the first one recorded.
pub fn overrun(kind: Overrun) -> Overrun {
    match current() {
        Some(mut budget) => {
            let first = *budget.overrun.get_or_insert(kind);
            store(budget);
            first
        }
        None => kind,
    }
}

/// Decoded bytes the open allowance still permits; `None` when work is not counted.
pub fn work_left() -> Result<Option<u64>, Overrun> {
    check()?;
    Ok(current().and_then(|budget| budget.work))
}

/// Bytes the open allowance can still hold; `None` when holding is not counted.
pub fn holding_left() -> Result<Option<u64>, Overrun> {
    check()?;
    Ok(current().and_then(|budget| budget.holding))
}

/// Whether `bytes` more can be held now.
pub fn fits(bytes: u64) -> bool {
    match holding_left() {
        Ok(Some(left)) => bytes <= left,
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Spend `units` produced bytes of the work allowance.
pub fn spend_work(units: u64) -> Result<(), Overrun> {
    check()?;
    let Some(mut budget) = current() else { return Ok(()) };
    let Some(left) = budget.work else { return Ok(()) };
    match left.checked_sub(units) {
        Some(left) => {
            budget.work = Some(left);
            store(budget);
            Ok(())
        }
        None => Err(overrun(Overrun::Work)),
    }
}

fn refund(id: u64, bytes: u64) {
    if id == 0 || bytes == 0 {
        return;
    }
    if let Some(mut budget) = current()
        && budget.id == id
        && let Some(left) = budget.holding
    {
        budget.holding = Some(left + bytes);
        store(budget);
    }
}

/// Bytes charged to the holding allowance that opened while they were charged, returned on drop.
///
/// A charge belongs to the thread and the allowance it was made under; dropped under another one
/// it returns nothing, so a stale charge can never inflate a later document's allowance.
#[derive(Debug, Default)]
pub struct Held {
    bytes: u64,
    id: u64,
}

impl Held {
    /// A charge of nothing.
    pub const fn none() -> Self {
        Self { bytes: 0, id: 0 }
    }

    /// Charge `bytes` now.
    pub fn new(bytes: u64) -> Result<Self, Overrun> {
        let mut held = Self::none();
        held.charge(bytes)?;
        Ok(held)
    }

    /// Bytes this charge holds.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Add `bytes` to this charge; an overrun charges nothing and is remembered.
    pub fn charge(&mut self, bytes: u64) -> Result<(), Overrun> {
        check()?;
        let Some(mut budget) = current() else { return Ok(()) };
        let Some(left) = budget.holding else { return Ok(()) };
        let Some(left) = left.checked_sub(bytes) else {
            return Err(overrun(Overrun::Holding));
        };
        if self.id != budget.id {
            // Bytes of a closed allowance are not this one's to return.
            *self = Self { bytes: 0, id: budget.id };
        }
        budget.holding = Some(left);
        store(budget);
        self.bytes += bytes;
        Ok(())
    }

    /// Return `bytes` of this charge (at most what it holds).
    pub fn release(&mut self, bytes: u64) {
        let bytes = bytes.min(self.bytes);
        self.bytes -= bytes;
        refund(self.id, bytes);
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        refund(self.id, self.bytes);
    }
}

/// A growth that could not be made.
#[derive(Debug)]
pub enum GrowError {
    /// The holding allowance cannot hold the new capacity: the document's limit.
    Limit(Overrun),
    /// The allocator refused a capacity the allowance had admitted: the environment's failure.
    Alloc(TryReserveError),
}

impl std::fmt::Display for GrowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Limit(overrun) => overrun.fmt(f),
            Self::Alloc(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for GrowError {}

fn bytes_of<T>(elements: usize) -> Option<u64> {
    (elements as u64).checked_mul(std::mem::size_of::<T>() as u64)
}

/// Make room for `additional` more elements of `vec`, whose capacity `held` already holds.
///
/// The new capacity is charged before it is allocated. While the vector moves, its old and new
/// buffers both exist and both stay charged; the old one is returned once the move is done.
/// Capacity doubles while the allowance admits the doubled size and grows exactly to the need
/// otherwise, so a growth the allowance can hold is never refused for the size of its step.
pub fn reserve<T>(vec: &mut Vec<T>, additional: usize, held: &mut Held) -> Result<(), GrowError> {
    let limit = || GrowError::Limit(overrun(Overrun::Holding));
    let needed = vec.len().checked_add(additional).ok_or_else(limit)?;
    if needed <= vec.capacity() {
        return Ok(());
    }
    let old = bytes_of::<T>(vec.capacity()).ok_or_else(limit)?;
    let doubled = needed.max(vec.capacity().saturating_mul(2)).max(4);
    let target = if bytes_of::<T>(doubled).is_some_and(fits) { doubled } else { needed };
    let new = bytes_of::<T>(target).ok_or_else(limit)?;
    held.charge(new).map_err(GrowError::Limit)?;
    if let Err(error) = vec.try_reserve_exact(target - vec.len()) {
        held.release(new);
        return Err(GrowError::Alloc(error));
    }
    // `try_reserve_exact` may hand out more than asked; that surplus is held too.
    let got = bytes_of::<T>(vec.capacity()).ok_or_else(limit)?;
    if got > new {
        held.charge(got - new).map_err(GrowError::Limit)?;
    }
    held.release(old);
    Ok(())
}

/// Shrink `vec` to its length when the allowance can hold the smaller buffer next to the old one
/// for the move; otherwise keep the capacity, which is already held.
pub fn shrink<T>(vec: &mut Vec<T>, held: &mut Held) {
    let (Some(old), Some(new)) = (bytes_of::<T>(vec.capacity()), bytes_of::<T>(vec.len())) else { return };
    if new >= old || !fits(new) {
        return;
    }
    if held.charge(new).is_err() {
        return;
    }
    vec.shrink_to_fit();
    let got = bytes_of::<T>(vec.capacity()).unwrap_or(old);
    held.release(old + new - got.min(old + new));
}

/// Bytes owned together with their charge, which the last owner returns on drop.
#[derive(Debug, Default)]
pub struct HeldBytes {
    bytes: Vec<u8>,
    held: Held,
}

impl HeldBytes {
    /// Charge bytes that already exist: a decoder's output, counted while it was produced and
    /// handed here before anything else is allocated.
    pub fn hold(bytes: Vec<u8>) -> Result<Self, Overrun> {
        let held = Held::new(bytes.capacity() as u64)?;
        Ok(Self { bytes, held })
    }

    /// Append `data`, charging any growth before it is allocated.
    pub fn extend(&mut self, data: &[u8]) -> Result<(), GrowError> {
        reserve(&mut self.bytes, data.len(), &mut self.held)?;
        self.bytes.extend_from_slice(data);
        Ok(())
    }
}

impl std::ops::Deref for HeldBytes {
    type Target = Vec<u8>;

    fn deref(&self) -> &Vec<u8> {
        &self.bytes
    }
}

impl AsRef<[u8]> for HeldBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left() -> u64 {
        holding_left().unwrap().unwrap()
    }

    #[test]
    fn work_admits_its_size_and_stays_spent() {
        let ((), overrun) = with_budget(Some(10), None, || {
            spend_work(10).unwrap();
            assert_eq!(spend_work(1), Err(Overrun::Work));
            assert_eq!(work_left(), Err(Overrun::Work));
            // Once overrun, holding fails too: nothing more is allocated for this document.
            assert_eq!(Held::new(0).map(|_| ()), Err(Overrun::Work));
        });
        assert_eq!(overrun, Some(Overrun::Work));
        assert_eq!(spend_work(u64::MAX), Ok(()), "nothing is counted without an allowance");
    }

    #[test]
    fn a_charge_follows_its_owner() {
        let ((), overrun) = with_budget(None, Some(100), || {
            let a = Held::new(60).unwrap();
            assert_eq!(left(), 40);
            let mut b = Held::new(40).unwrap();
            assert_eq!(left(), 0);
            b.release(15);
            assert_eq!(left(), 15);
            drop(a);
            assert_eq!(left(), 75);
            drop(b);
            assert_eq!(left(), 100);
        });
        assert_eq!(overrun, None);
    }

    #[test]
    fn holding_past_the_allowance_is_the_first_overrun() {
        let (kept, overrun) = with_budget(Some(5), Some(100), || {
            let kept = Held::new(100).unwrap();
            assert_eq!(Held::new(1).map(|_| ()), Err(Overrun::Holding));
            // A later work overrun does not replace the first one.
            assert_eq!(spend_work(6), Err(Overrun::Holding));
            kept
        });
        assert_eq!(overrun, Some(Overrun::Holding));
        // Dropped after its allowance closed, the charge returns nothing anywhere.
        drop(kept);
        assert_eq!(holding_left(), Ok(None));
    }

    #[test]
    fn growth_is_charged_before_it_is_allocated() {
        let ((), overrun) = with_budget(None, Some(1000), || {
            let mut held = Held::none();
            let mut vec: Vec<u64> = Vec::new();
            reserve(&mut vec, 3, &mut held).unwrap();
            assert_eq!((vec.capacity(), held.bytes()), (4, 32));
            vec.extend([1, 2, 3, 4]);
            reserve(&mut vec, 1, &mut held).unwrap();
            assert_eq!((vec.capacity(), held.bytes(), left()), (8, 64, 936));
        });
        assert_eq!(overrun, None);

        let ((), overrun) = with_budget(None, Some(300), || {
            let mut held = Held::none();
            let mut vec: Vec<u64> = Vec::new();
            reserve(&mut vec, 16, &mut held).unwrap();
            vec.extend(0..16);
            assert_eq!(left(), 172);
            // Doubling to 32 (256 B) does not fit; the exact 17 (136 B) does, so it is not refused.
            reserve(&mut vec, 1, &mut held).unwrap();
            assert_eq!((vec.capacity(), held.bytes(), left()), (17, 136, 164));
        });
        assert_eq!(overrun, None);
    }

    #[test]
    fn growth_past_the_allowance_is_a_limit_and_an_allocator_refusal_is_not() {
        let ((), overrun) = with_budget(None, Some(1000), || {
            let mut held = Held::none();
            let mut vec: Vec<u64> = Vec::new();
            reserve(&mut vec, 16, &mut held).unwrap();
            assert_eq!(vec.capacity(), 16);
            vec.extend(0..16);
            // 116 elements (928 B) cannot sit next to the held 128 B: a limit, nothing allocated.
            assert!(matches!(reserve(&mut vec, 100, &mut held), Err(GrowError::Limit(Overrun::Holding))));
            assert_eq!(vec.capacity(), 16);
        });
        assert_eq!(overrun, Some(Overrun::Holding));

        let ((), overrun) = with_budget(None, Some(u64::MAX), || {
            let mut held = Held::none();
            let mut vec: Vec<u64> = Vec::new();
            let error = reserve(&mut vec, usize::MAX / 16, &mut held).unwrap_err();
            assert!(matches!(error, GrowError::Alloc(_)), "{error:?}");
            assert_eq!(held.bytes(), 0, "a refused allocation returns its charge");
        });
        assert_eq!(overrun, None, "the allocator's refusal is not the document's overrun");
    }

    #[test]
    fn shrinking_returns_the_spare_capacity() {
        let ((), _) = with_budget(None, Some(1000), || {
            let mut held = Held::none();
            let mut vec: Vec<u8> = Vec::new();
            reserve(&mut vec, 100, &mut held).unwrap();
            vec.extend([1; 10]);
            shrink(&mut vec, &mut held);
            assert_eq!(held.bytes(), vec.capacity() as u64);
            assert_eq!(left(), 1000 - vec.capacity() as u64);
        });
    }

    #[test]
    fn held_bytes_return_their_charge_with_the_last_owner() {
        let ((), _) = with_budget(None, Some(1000), || {
            let mut bytes = HeldBytes::hold(Vec::with_capacity(10)).unwrap();
            assert_eq!(left(), 990);
            bytes.extend(&[7; 20]).unwrap();
            assert_eq!(&bytes[..], &[7; 20]);
            assert_eq!(left(), 1000 - bytes.capacity() as u64);
            let shared = std::sync::Arc::new(bytes);
            let other = std::sync::Arc::clone(&shared);
            drop(shared);
            assert!(left() < 1000);
            drop(other);
            assert_eq!(left(), 1000);
        });
    }
}
