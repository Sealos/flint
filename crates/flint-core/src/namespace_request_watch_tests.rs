use super::*;

#[tokio::test(start_paused = true)]
async fn the_idle_grace_restarts_after_the_last_viewer_leaves() {
    let watch = Arc::new(RequestWatch::default());
    let first = watch.subscribe();
    let second = watch.subscribe();
    let wait = watch.clone();
    let task = tokio::spawn(async move { idle(&wait.totals, &wait.opened).await });
    drop(first);
    tokio::time::advance(IDLE).await;
    assert!(!task.is_finished());

    drop(second);
    tokio::task::yield_now().await;
    tokio::time::advance(IDLE / 2).await;
    let reopened = watch.subscribe();
    tokio::time::advance(IDLE).await;
    assert!(!task.is_finished());
    drop(reopened);
    tokio::task::yield_now().await;
    tokio::time::advance(IDLE - Duration::from_secs(1)).await;
    assert!(!task.is_finished());
    tokio::time::advance(Duration::from_secs(1)).await;
    task.await.unwrap();
}
