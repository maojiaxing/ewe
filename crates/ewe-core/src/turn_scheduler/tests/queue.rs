use super::*;
use Disposition::*;

#[test]
fn missing_stop_requires_a_receipt_then_current_explicit_confirmation() -> Result<()> {
    let mut f=Fixture::new();
    let thread_id=f.thread;
    let domain=f.store.domain_id();
    let run_id=f.enqueue("A");
    let start=f.start("A");
    let stop=id();
    let b=f.send(&Command::Submit {thread_id,prompt:"B".into(),after_stop:Some(stop)}).target_id;
    f.observe(start,id(),Some(StopReason::Completed),true,true);
    let snap=f.store.snapshot(thread_id)?;
    let confirm=|expected_revision| Command::ConfirmQueued{thread_id,run_id:b,expected_revision};
    assert_eq!(snap.runs[1].queue_block.as_deref(),Some("stop_missing"));
    assert_eq!(f.send(&confirm(snap.queue_revision)).disposition,Conflict);
    let cmd=Command::Stop{thread_id,run_id};
    f.store.submit(domain,"bob",stop,&cmd)?;
    assert_eq!(f.store.snapshot(thread_id)?.revision,snap.revision);
    assert_eq!(f.store.submit(domain,"alice",stop,&cmd)?.disposition,AlreadyDone);
    assert_eq!(f.send(&confirm(snap.queue_revision)).reason.as_deref(),Some("queue_changed"));
    let now=f.store.snapshot(thread_id)?;
    assert_eq!(now.runs[1].queue_block.as_deref(),Some("stop_not_accepted"));
    assert_eq!(f.store.submit(domain,"bob",id(),&confirm(now.queue_revision))?.disposition,Conflict);
    assert!(f.claim().is_none());
    f.enqueue("other");
    let current=confirm(f.store.snapshot(thread_id)?.queue_revision);
    let accepted=f.send(&current);
    assert_eq!(accepted.disposition,Accepted);
    assert_eq!(f.store.submit(domain,"alice",accepted.command_id,&current)?,accepted);
    let other=f.start("other");
    f.observe(other,id(),Some(StopReason::Failed),true,true);
    let now=f.store.snapshot(thread_id)?;
    assert_eq!(now.runs.last().unwrap().queue_block.as_deref(),Some("predecessor_unsuccessful"));
    assert!(f.claim().is_none());
    assert_eq!(f.send(&confirm(now.queue_revision)).disposition,Accepted);
    f.start("B");
    Ok(())
}

#[test]
fn only_definitively_rejected_open_can_be_retired_for_a_new_attempt() -> Result<()> {
    let mut f=Fixture::new();
    let thread_id=f.thread;
    f.enqueue("A");
    let step=|f:&mut Fixture| f.store.session_step(thread_id,&f.target.spec,f.delivery(),true);
    let retry=|f:&mut Fixture| f.send(&Command::RetryOpen{thread_id,expected_revision:f.store.snapshot(thread_id).unwrap().queue_revision});
    let SessionStep::Open(first)=step(&mut f)? else {panic!()};
    assert_eq!(retry(&mut f).disposition,Conflict);
    assert!(matches!(step(&mut f)?,SessionStep::Query(id) if id==first));
    f.store.record_open(f.store.domain_id(),first,&f.target.spec,Err("session_open_rejected"))?;
    assert_eq!(retry(&mut f).disposition,Accepted);
    let SessionStep::Open(second)=step(&mut f)? else {panic!()};
    assert_ne!(first,second);
    f.store.record_open(f.store.domain_id(),second,&f.target.spec,Err("effective_session_mismatch"))?;
    assert_eq!(retry(&mut f).disposition,Conflict);
    assert!(matches!(step(&mut f)?,SessionStep::Blocked(_)));
    Ok(())
}
