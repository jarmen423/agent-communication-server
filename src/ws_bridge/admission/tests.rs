//! The books: deadlines, eviction and its per-address rule, release on drop,
//! and the accept loop's wait.

use super::*;
use std::net::Ipv4Addr;

const HERE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

fn peer(n: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(192, 0, 2, n))
}

fn admission(max_unfinished: usize) -> Arc<Admission> {
    Admission::new(WsBridgeLimits {
        handshake_timeout: Duration::from_millis(300),
        response_timeout: Duration::from_millis(600),
        max_unfinished,
        ..Default::default()
    })
}

async fn pending() {
    std::future::pending::<()>().await
}

/// `took` is `want`, give or take a scheduler.
fn about(took: Duration, want: Duration) -> bool {
    took >= want.saturating_sub(Duration::from_millis(20))
        && took < want + Duration::from_millis(250)
}

#[tokio::test]
async fn the_deadline_counts_from_the_accept_and_never_restarts() {
    let started = Instant::now();
    let ticket = admission(4).admit(HERE);
    // Work that keeps making progress doesn't move the deadline: each
    // step is its own future, like the head and then the upgrade.
    for _ in 0..4 {
        let step = tokio::time::sleep(Duration::from_millis(50));
        assert_eq!(ticket.handshake(step).await, Ok(()));
    }
    assert_eq!(ticket.handshake(pending()).await, Err(Refusal::Deadline));
    let took = started.elapsed();
    assert!(about(took, Duration::from_millis(300)), "{took:?}");
    // Past the deadline nothing that has to wait gets any time.
    let again = Instant::now();
    assert_eq!(ticket.handshake(pending()).await, Err(Refusal::Deadline));
    assert!(again.elapsed() < Duration::from_millis(100));
    // A static response has its own, later, deadline on the same clock.
    assert_eq!(ticket.response(pending()).await, Err(Refusal::Deadline));
    let took = started.elapsed();
    assert!(about(took, Duration::from_millis(600)), "{took:?}");
}

#[tokio::test]
async fn one_too_many_evicts_the_oldest_and_only_the_oldest() {
    let admission = admission(3);
    let tickets: Vec<Ticket> = (0..3).map(|_| admission.admit(HERE)).collect();
    assert_eq!(admission.unfinished(), 3);
    let newcomer = admission.admit(HERE);
    assert_eq!(admission.unfinished(), 3);
    assert_eq!(tickets[0].handshake(pending()).await, Err(Refusal::Evicted));
    for ticket in tickets.iter().skip(1).chain([&newcomer]) {
        assert_eq!(ticket.handshake(async {}).await, Ok(()));
    }
    // The evicted connection can't become a session any more.
    let mut tickets = tickets.into_iter();
    assert_eq!(
        tickets.next().unwrap().into_session(),
        Err(Refusal::Evicted)
    );
    // A session is off the books, and can't be evicted.
    assert_eq!(tickets.next().unwrap().into_session(), Ok(()));
    assert_eq!(admission.unfinished(), 2);
    let _more: Vec<Ticket> = (0..5).map(|_| admission.admit(HERE)).collect();
    assert_eq!(admission.unfinished(), 3);
}

#[tokio::test]
async fn a_peer_with_more_than_its_share_loses_its_own_oldest_first() {
    // Eight places, so more than two for one address is over its share.
    let admission = admission(8);
    let slow_client = admission.admit(peer(1)); // the oldest of all
    let flood: Vec<Ticket> = (0..7).map(|_| admission.admit(peer(66))).collect();
    // Whoever arrives next, it is the flooding address that makes room.
    let newcomers = [
        admission.admit(peer(66)),
        admission.admit(peer(2)),
        admission.admit(peer(66)),
    ];
    for evicted in &flood[..3] {
        assert_eq!(evicted.handshake(pending()).await, Err(Refusal::Evicted));
    }
    for kept in flood[3..].iter().chain(&newcomers).chain([&slow_client]) {
        assert_eq!(kept.handshake(async {}).await, Ok(()));
    }
    drop((flood, newcomers));

    // Nobody over their share: the oldest of all goes, whoever it is.
    let others: Vec<Ticket> = (10..17).map(|n| admission.admit(peer(n))).collect();
    assert_eq!(admission.unfinished(), 8);
    let _newcomer = admission.admit(peer(66));
    let evicted = slow_client.handshake(pending()).await;
    assert_eq!(evicted, Err(Refusal::Evicted));
    for kept in &others {
        assert_eq!(kept.handshake(async {}).await, Ok(()));
    }
}

#[tokio::test]
async fn a_dropped_ticket_is_off_the_books_on_every_path() {
    let admission = admission(2);
    drop(admission.admit(HERE)); // refused, closed, timed out, answered
    assert_eq!(admission.unfinished(), 0);
    let old = admission.admit(HERE);
    let _a = admission.admit(HERE);
    let _b = admission.admit(HERE); // evicts `old`
    assert_eq!(admission.books().unwinding.len(), 1);
    drop(old);
    assert_eq!(admission.books().unwinding.len(), 0);
    assert_eq!(admission.unfinished(), 2);
}

fn admission_waiting(unwind_wait: Duration) -> Arc<Admission> {
    Arc::new(Admission {
        limits: WsBridgeLimits {
            max_unfinished: 1,
            ..Default::default()
        },
        books: Mutex::default(),
        unwound: Notify::new(),
        unwind_wait,
    })
}

#[tokio::test]
async fn accepting_waits_for_an_evicted_connection_to_end() {
    let admission = admission_waiting(Duration::from_secs(30));
    admission.unwound().await; // nothing evicted: no wait
    let old = admission.admit(HERE);
    let _new = admission.admit(HERE); // evicts `old`
    let waiter = {
        let admission = admission.clone();
        tokio::spawn(async move { admission.unwound().await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished());
    drop(old);
    tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("woken by the evicted connection's end")
        .unwrap();
}

#[tokio::test]
async fn a_task_that_does_not_end_holds_accepting_up_once_and_briefly() {
    let wait = Duration::from_millis(300);
    let admission = admission_waiting(wait);
    let stuck = admission.admit(HERE);
    let evicted_at = Instant::now();
    let _new = admission.admit(HERE); // evicts `stuck`, which stays alive
                                      // Cancelling and restarting the wait, as the accept loop's `select!`
                                      // does whenever another task ends, doesn't extend it.
    for _ in 0..3 {
        let cut_short = tokio::time::timeout(wait / 6, admission.unwound()).await;
        assert!(cut_short.is_err(), "still waiting for the evicted task");
    }
    admission.unwound().await;
    let took = evicted_at.elapsed();
    assert!(about(took, wait), "{took:?}");
    // After that nobody waits for it again ...
    let again = Instant::now();
    admission.unwound().await;
    assert!(again.elapsed() < wait / 2);
    // ... and its late end is not taken for somebody else's.
    let _third = admission.admit(HERE); // evicts `_new`
    drop(stuck);
    assert_eq!(admission.books().unwinding.len(), 1);
}
