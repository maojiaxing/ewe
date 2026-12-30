use super::*;
use CheckpointStage::{Applied, Bound, Prepared};
use Disposition::*;

fn checkpoint(f:&Fixture, run_id:Uuid,after_turn_id:Uuid,epoch:u32)->Command {
    Command::PlanHandoff{thread_id:f.thread,run_id,after_turn_id,epoch,summary:"checked".into(),markdown:"## 进度\n- [ ] 完成测试".into(),workspace_version:"tree-1".into()}
}

fn plan(f:&mut Fixture)->(Uuid,Uuid,Uuid){
    let run=f.enqueue("work");
    let start=f.start("work");
    let turn=id();
    f.observe(start,turn,None,false,false);
    assert_eq!(f.send(&checkpoint(f,run,turn,2)).disposition,Conflict);
    assert_eq!(f.send(&checkpoint(f,run,turn,1)).disposition,Accepted);
    assert_eq!(f.send(&checkpoint(f,run,turn,1)).disposition,Conflict);
    (run,start,turn)
}

fn step(f:&mut Fixture)->Result<SessionStep>{
    f.store.session_step(f.thread,&f.target.spec,f.delivery(),true)
}

fn close(f:&mut Fixture)->Result<()> {
    assert!(f.store.claim(f.thread,&f.target,f.delivery(),true)?.is_none());
    assert!(matches!(step(f)?,SessionStep::Idle));
    let close=f.store.pending_maintenance()?.into_iter().find(|m|matches!(m.kind,MaintenanceKind::Close(_))).unwrap();
    assert!(f.store.claim_maintenance(close.operation_id,f.delivery())?);
    assert!(matches!(step(f)?,SessionStep::Idle));
    f.store.record_maintenance(f.store.domain_id(),close.operation_id,MaintenanceResult::Closed)
}

#[test]
fn rotation_retains_foreground_budget_and_uses_one_new_session_after_restart()->Result<()> {
    let mut f=Fixture::new();
    let (run,start,turn)=plan(&mut f);
    let thread_id=f.thread;
    let domain=f.store.domain_id();
    f.enqueue("B");
    f.observe(start,turn,Some(StopReason::Completed),false,true);
    assert!(f.claim().is_none());
    assert!(!f.store.pending_maintenance()?.iter().any(|m|matches!(m.kind,MaintenanceKind::Close(_))));
    f.observe(start,turn,Some(StopReason::Completed),true,true);
    let old=f.target.session_id;
    close(&mut f)?;
    let SessionStep::Open(open)=step(&mut f)? else {panic!()};
    drop(f.store);
    f.store=TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    assert!(matches!(step(&mut f)?,SessionStep::Query(found) if found==open));
    assert!(f.store.record_open(domain,open,&f.target.spec,Ok((old,2))).is_err());
    let snap=f.store.snapshot(thread_id)?;
    assert_eq!(snap.runs[0].checkpoints[0].stage,Prepared);
    f.send(&Command::Supplement{thread_id,run_id:run,expected_revision:snap.runs[0].control_revision,prompt:"new input".into()});
    f.target.session_id=id();
    f.store.record_open(domain,open,&f.target.spec,Ok((f.target.session_id,1)))?;
    drop(f.store);
    f.store=TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    let snap=f.store.snapshot(thread_id)?;
    assert_eq!(snap.runs[0].epoch,2);
    assert_eq!(snap.runs[0].checkpoints[0].stage,Bound);
    let prompt=snap.runs[0].next_prompt.as_ref().unwrap();
    assert!(prompt.contains("完成测试"));
    let resume=f.start(&format!("{prompt}\n\nnew input"));
    assert!(f.claim().is_none());
    let next=id();
    f.observe(resume,next,None,false,false);
    let snap=f.store.snapshot(thread_id)?;
    assert_eq!(snap.runs[0].checkpoints[0].stage,CheckpointStage::Accepted);
    assert_eq!(snap.runs[0].checkpoints[0].resume_start,Some(resume));
    assert_eq!(snap.runs[0].starts_remaining,MAX_ROOT_STARTS-2);
    f.store.observe(domain,&f.target,resume,Evidence::Execution{turn_id:next,stop_reason:Some(StopReason::Completed),released:true,effects:Effects::None,last_seq:0,input_ack:Some(true),usage:None})?;
    assert_eq!(f.store.snapshot(thread_id)?.runs[0].checkpoints[0].stage,Applied);
    f.start("B");
    Ok(())
}

#[test]
fn stop_during_rotation_closes_orphan_without_a_resume_start()->Result<()> {
    let mut f=Fixture::new();
    let (run_id,start,turn)=plan(&mut f);
    f.observe(start,turn,Some(StopReason::Completed),true,true);
    close(&mut f)?;
    let SessionStep::Open(open)=step(&mut f)? else {panic!()};
    let thread_id=f.thread;
    f.send(&Command::Stop{thread_id,run_id});
    f.enqueue("B");
    let orphan=id();
    f.store.record_open(f.store.domain_id(),open,&f.target.spec,Ok((orphan,1)))?;
    assert!(matches!(step(&mut f)?,SessionStep::Idle));
    assert!(f.store.pending_maintenance()?.into_iter().any(|m|matches!(m.kind,MaintenanceKind::Close(t) if t.session_id==orphan)));
    let s=f.store.snapshot(thread_id)?;
    assert_eq!(s.runs[0].state,Stopped);
    assert_eq!(s.runs[0].epoch,1);
    assert_eq!(s.runs[0].turns.len(),1);
    Ok(())
}

#[test]
fn unchanged_workspace_pauses_before_third_automatic_close()->Result<()> {
    let mut f=Fixture::new();
    let (run_id,mut start,mut turn)=plan(&mut f);
    for epoch in 1..=3 {
        f.observe(start,turn,Some(StopReason::Completed),true,true);
        if epoch==3 {break;}
        close(&mut f)?;
        f.target.session_id=id();
        let Some(Dispatch::Start{start_id,..})=f.claim() else {panic!()};
        start=start_id;
        turn=id();
        f.observe(start,turn,None,false,true);
        assert_eq!(f.send(&checkpoint(&f,run_id,turn,epoch+1)).disposition,Accepted);
    }
    assert_eq!(f.states(),[Paused]);
    assert!(f.claim().is_none());
    let thread_id=f.thread;
    let revision=f.store.snapshot(thread_id)?.runs[0].control_revision;
    f.send(&Command::Stop{thread_id,run_id});
    assert_eq!(f.send(&Command::Resume{thread_id,run_id,expected_revision:revision}).disposition,Conflict);
    assert!(f.claim().is_none());
    Ok(())
}
