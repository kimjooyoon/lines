use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use lines::{Document, Part, Signer, Store, Text, Whole};

struct Counting;

#[global_allocator]
static COUNTING: Counting = Counting;

thread_local! { static HEAP: Cell<[u64; 2]> = const { Cell::new([0; 2]) }; }

fn count(bytes: usize) {
    _ = HEAP.try_with(|heap| {
        let [calls, all] = heap.get();
        heap.set([calls + 1, all + bytes as u64]);
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        unsafe { System.dealloc(at, layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size);
        unsafe { System.realloc(at, layout, size) }
    }
}

struct Sums {
    text: Text,
    total: Whole<u64>,
}

impl Document for Sums {
    fn new(text: Text) -> Self {
        Sums { text, total: Whole::default() }
    }

    fn text(&mut self) -> &mut Text {
        &mut self.text
    }

    fn check(&self, line: &str) -> Result<(), String> {
        line.rsplit(' ').next().and_then(|n| n.parse::<u64>().ok()).map(|_| ()).ok_or_else(|| "no amount".into())
    }

    fn add(&mut self, _: u64, line: &str) -> Result<(), String> {
        *self.total += line.rsplit(' ').next().and_then(|n| n.parse::<u64>().ok()).ok_or("no amount")?;
        Ok(())
    }

    fn parts(&mut self) -> Vec<&mut dyn Part> {
        vec![&mut self.total]
    }

    fn signer<'a>(&self, _: &'a str) -> Signer<'a> {
        Signer::Nobody
    }
}

#[test]
#[ignore = "a measurement"]
fn unmeasured_payout_cost() {
    let folder = std::env::temp_dir().join(format!("unmeasured-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("ledger");
    let claims: String = (0..4096).map(|i| format!("pay id{i} 5\n")).collect();
    let mut best = [u64::MAX; 2];
    for _ in 0..5 {
        std::fs::write(&path, "").unwrap();
        let mut store = Store::<Sums>::with_keys(path.to_str().unwrap(), folder.join("keys"));
        let revision = store.read_versioned().unwrap().1;
        let before = HEAP.get();
        let (_, total) = store.add_at_with(&claims, &revision, |sums| *sums.total).unwrap();
        let after = HEAP.get();
        assert_eq!(total, 4096 * 5);
        best = [best[0].min(after[0] - before[0]), best[1].min(after[1] - before[1])];
    }
    println!("measured payout.plain.4096.allocations {} allocations", best[0]);
    println!("measured payout.plain.4096.allocated_bytes {} bytes", best[1]);
    std::fs::remove_dir_all(folder).unwrap();
}
