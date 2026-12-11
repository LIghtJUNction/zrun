//! Linux-only, bounded synthetic Pool cancellation probe. See the lifecycle
//! measurement record for build commands, external limits and interpretation.

use std::{
    future::{Future, poll_fn},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use zrun::{JoinError, Pool, SpawnError, TimerError};
struct Payload(Vec<u8>, Arc<AtomicUsize>);
impl Drop for Payload {
    fn drop(&mut self) {
        self.1.fetch_add(1, Ordering::SeqCst);
    }
}
fn rss() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find(|l| l.starts_with("VmRSS:"))
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}
fn main() {
    let workers: usize = std::env::args().nth(1).unwrap().parse().unwrap();
    const CAP: usize = 512;
    let waves: usize = std::env::args()
        .nth(2)
        .map(|v| v.parse().unwrap())
        .unwrap_or(300);
    assert!([1, 4, 16].contains(&workers));
    assert!((1..=3000).contains(&waves));
    let mut pool = Pool::with_max_tasks(workers, CAP).unwrap();
    let timer = pool.timer();
    let drops = Arc::new(AtomicUsize::new(0));
    println!("phase,wave,rss_kib,active,queued,timers,drops");
    println!("baseline,0,{},0,0,0,0", rss());
    for wave in 0..waves {
        let armed = Arc::new(AtomicUsize::new(0));
        let mut jobs = Vec::with_capacity(CAP);
        for _ in 0..CAP {
            let timer = timer.clone();
            let armed = armed.clone();
            let payload = Payload(vec![0x5a; 8192], drops.clone());
            jobs.push(
                pool.spawn(async move {
                    let payload = payload;
                    let mut sleep = pin!(timer.sleep(Duration::from_secs(86400)));
                    let mut counted = false;
                    poll_fn(|cx| {
                        let p = sleep.as_mut().poll(cx);
                        if p.is_pending() && !counted {
                            counted = true;
                            armed.fetch_add(1, Ordering::SeqCst);
                        }
                        p
                    })
                    .await
                    .unwrap();
                    std::hint::black_box(payload.0[0]);
                })
                .unwrap(),
            );
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while armed.load(Ordering::SeqCst) != CAP {
            assert!(
                Instant::now() < deadline,
                "arm deadline: armed={} stats={:?}",
                armed.load(Ordering::SeqCst),
                pool.stats()
            );
            std::thread::yield_now();
        }
        assert_eq!(pool.stats().timer_entries, CAP);
        assert!(matches!(
            pool.spawn(async {}),
            Err(SpawnError::AtCapacity { capacity: CAP })
        ));
        assert_eq!(
            pool.block_on(timer.sleep(Duration::from_secs(86400))),
            Err(TimerError::CapacityExceeded { capacity: CAP })
        );
        if wave % 10 == 0 {
            let s = pool.stats();
            println!(
                "armed,{wave},{},{},{},{},{}",
                rss(),
                s.active_tasks,
                s.queued_tasks,
                s.timer_entries,
                drops.load(Ordering::SeqCst)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
        for j in &jobs {
            j.abort();
            j.abort();
        }
        pool.block_on(async {
            for j in jobs {
                assert_eq!(j.await, Err(JoinError::Cancelled));
            }
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let s = pool.stats();
            if s.active_tasks == 0 && s.queued_tasks == 0 && s.timer_entries == 0 {
                break;
            }
            assert!(Instant::now() < deadline, "drain deadline {s:?}");
            std::thread::yield_now();
        }
        assert_eq!(drops.load(Ordering::SeqCst), (wave + 1) * CAP);
        let s = pool.stats();
        println!(
            "drained,{wave},{},{},{},{},{}",
            rss(),
            s.active_tasks,
            s.queued_tasks,
            s.timer_entries,
            drops.load(Ordering::SeqCst)
        );
    }
    pool.block_on(timer.sleep(Duration::from_millis(10)))
        .unwrap();
    let job = pool.spawn(async { 42 }).unwrap();
    assert_eq!(pool.block_on(job), Ok(42));
    pool.shutdown();
    assert!(matches!(pool.spawn(async {}), Err(SpawnError::Shutdown)));
    let s = pool.stats();
    println!(
        "shutdown,{waves},{},{},{},{},{}",
        rss(),
        s.active_tasks,
        s.queued_tasks,
        s.timer_entries,
        drops.load(Ordering::SeqCst)
    );
}
