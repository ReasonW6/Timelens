use crate::i18n::tr;
use anyhow::{Context, Result, anyhow, bail};
use slint::{ComponentHandle, Timer, TimerMode};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use timelens_storage::{Refusal, Storage, StorageError};

use crate::RecoveryWindow;

enum Update {
    Ready(Storage, String),
    Opened(Storage),
    Archive(PathBuf),
    Upgrade(String),
    Failed(String),
    Canceled,
}

/// What upgrading the dataset does, for the user to agree to first.
fn upgrade_notice((from, to): (i64, i64)) -> String {
    tr!(
        "需要将数据结构从版本 {} 升级到 {}。这会重建快照与缺失记录的约束，保留全部记录。升级期间会锁定数据库，并建立临时加密安全副本；检查成功后删除副本，失败自动回滚。",
        from,
        to
    )
}

pub fn open(data: Result<PathBuf>, control: &Path, force: bool) -> Result<Storage> {
    let (source, detail, upgrade) = match data {
        Ok(source) => {
            let check = Storage::pending_upgrade(&source);
            match check {
                Ok(Some(versions)) if !force => (source, upgrade_notice(versions), true),
                Ok(_) if !force => match Storage::open(&source) {
                    Ok(storage) => return Ok(storage),
                    Err(error) => (source, error.to_string(), false),
                },
                Ok(_) => (
                    source,
                    tr!("你可以检查原位置，或将数据恢复到另一个目录。").into(),
                    false,
                ),
                Err(error) => (source, error.to_string(), false),
            }
        }
        Err(error) => (control.into(), error.to_string(), false),
    };
    // Nobody can answer the recovery window in a headless QA run.
    #[cfg(debug_assertions)]
    if crate::qa::headless() {
        bail!("headless QA cannot recover {}: {detail}", source.display());
    }
    let window = RecoveryWindow::new()?;
    crate::i18n::apply_interface(&window.global::<crate::Theme>());
    window.set_source(source.display().to_string().into());
    // The control directory to start with; beside the damaged dataset once a
    // check off this thread (a disconnected network drive can take long) finds
    // that its parent takes a new directory, unless one was chosen meanwhile.
    let name = format!(
        "Timelens-recovery-{}",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    );
    let initial = control.join(&name).display().to_string();
    window.set_destination(initial.as_str().into());
    // Once any action starts, the location it used stays the one shown.
    let acted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(parent) = source.parent().map(Path::to_path_buf) {
        let weak = window.as_weak();
        let acted = Arc::clone(&acted);
        std::thread::spawn(move || {
            if accepts_new_directory(&parent) {
                let beside = parent.join(&name).display().to_string();
                let _ = weak.upgrade_in_event_loop(move |window| {
                    if !acted.load(std::sync::atomic::Ordering::Acquire)
                        && !window.get_busy()
                        && window.get_destination() == initial.as_str()
                    {
                        window.set_destination(beside.into());
                    }
                });
            }
        });
    }
    window.set_detail(detail.as_str().into());
    window.set_upgrade(upgrade);
    let candidate = Arc::new(Mutex::new(None::<Storage>));
    let candidate_for_updates = Arc::clone(&candidate);
    let (sender, receiver) = mpsc::channel();
    let control = control.to_path_buf();
    let weak = window.as_weak();
    window.on_action(move|action|{
        let Some(w)=weak.upgrade()else{return;};if w.get_busy(){return;}
        acted.store(true,std::sync::atomic::Ordering::Release);
        let source=PathBuf::from(w.get_source().as_str());
        let destination=PathBuf::from(w.get_destination().as_str());
        let archive=PathBuf::from(w.get_archive().as_str());
        let password=zeroize::Zeroizing::new(w.get_password().to_string());
        let candidate=Arc::clone(&candidate);let sender=sender.clone();let control=control.clone();
        w.set_busy(true);w.set_status("".into());
        std::thread::spawn(move||{
            let result:Result<Update>=(||{
                if action==6{return Ok(crate::data_ui::choose_file(false,"zip")?.map_or(Update::Canceled,Update::Archive));}
                if action==5 && let Some(versions)=Storage::pending_upgrade(&source)? { return Ok(Update::Upgrade(upgrade_notice(versions))); }
                if action==0||action==5{
                    let storage=Storage::open(&source)?;
                    if !crate::local_config::resolve(&control).is_ok_and(|current|current==source){crate::local_config::publish(&control,&source)?;}
                    return Ok(Update::Opened(storage));
                }
                std::fs::create_dir_all(&control)?;
                let _collector=crate::data_ui::pause_collector(&control)?;
                if action==4 {
                    let mut storage=candidate.lock().map_err(|_|anyhow!(tr!("恢复状态不可用")))?.take().context(tr!("请先校验一个新数据集"))?;
                    storage.set_control_directory(&control)?;
                    crate::local_config::publish(&control,storage.data_directory())?;
                    return Ok(Update::Opened(storage));
                }
                let destination=Storage::validate_data_destination(&destination)?;
                let source=Storage::validate_data_destination(&source)?;
                if destination==source||destination.starts_with(&source)||source.starts_with(&destination){bail!(tr!("新旧目录必须分开，不能互相包含"));}
                if destination.exists()&&std::fs::read_dir(&destination)?.next().is_some(){bail!(tr!("请选择空的新目录"));}
                let parent=destination.parent().context(tr!("新目录无效"))?;std::fs::create_dir_all(parent)?;
                match action {
                    1=>{
                        crate::data_ui::remember_work_directory(&control,parent);
                        let prepared=Storage::prepare_restore(&archive,if password.is_empty(){None}else{Some(password.as_str())},parent)?;
                        let mut storage=Storage::open(&destination)?;
                        match storage.backup().replace(prepared,true) {
                            // The rules are written where the collector looks once this
                            // dataset is chosen, so here nothing waits for a restart.
                            Err(StorageError::Refused(Refusal::RestoredRulesPending))=>{}
                            replaced=>replaced?,
                        }
                        storage.maintenance().verify_integrity()?;
                        Ok(Update::Ready(storage,tr!("备份已恢复并通过校验。").into()))
                    },
                    2=>Ok(Update::Ready(Storage::open(&destination)?,tr!("已建立空数据集。原件继续保留在原位置。").into())),
                    3=>{
                        crate::data_ui::remember_work_directory(&control,parent);
                        let(storage,report)=Storage::recover_to_new_directory(&source,&destination)?;
                        let mut info=tr!("已恢复 {} 行；已知无效记录 {} 行，无法完整读取的表 {} 个，缺失图片 {} 张。采集与快照已暂停，请先检查排除规则。", report.copied_rows, report.discarded_rows, report.unreadable_tables, report.unavailable_images);
                        if report.retention_unknown {
                            info.push('\n');
                            info.push_str(tr!("原来的保留设置读不出来，现在设为永久保留，恢复的记录不会因为过期被清理；超过空间上限时仍会从最旧的删起。请到设置里重新选择保留多久和空间上限。"));
                        }
                        Ok(Update::Ready(storage,info))
                    },
                    _=>bail!(tr!("未知恢复操作")),
                }
            })();let _=sender.send(result.unwrap_or_else(|e|Update::Failed(e.to_string())));
        });
    });
    let selected = Rc::new(RefCell::new(None));
    let returned = Rc::clone(&selected);
    let weak = window.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(w) = weak.upgrade() else {
            return;
        };
        while let Ok(update) = receiver.try_recv() {
            w.set_busy(false);
            match update {
                Update::Ready(storage, info) => {
                    w.set_status(
                        tr!("{}\n新位置：{}", info, storage.data_directory().display()).into(),
                    );
                    if let Ok(mut candidate) = candidate_for_updates.lock() {
                        *candidate = Some(storage);
                        w.set_ready(true);
                    }
                    w.set_password("".into());
                }
                Update::Opened(storage) => {
                    *returned.borrow_mut() = Some(storage);
                    let _ = w.hide();
                }
                Update::Upgrade(info) => {
                    w.set_detail(info.into());
                    w.set_upgrade(true);
                }
                Update::Archive(path) => w.set_archive(path.display().to_string().into()),
                Update::Failed(error) => {
                    w.set_status(tr!("未切换数据位置：{}", error).into());
                    w.set_upgrade(false);
                }
                Update::Canceled => {}
            }
        }
    });
    window.show()?;
    // The recovery window keeps the light look.
    crate::window_chrome::apply(window.window(), false);
    crate::window_placement::fit_after_show(&window);
    window.run()?;
    selected
        .borrow_mut()
        .take()
        .ok_or_else(|| anyhow!(tr!("用户关闭了数据恢复窗口；原件仍保留")))
}

/// Whether the user can create a directory in `parent`. The probe has a fixed
/// name, so one left behind by an earlier check is removed by the next.
pub(crate) fn accepts_new_directory(parent: &Path) -> bool {
    let probe = parent.join("timelens-write-probe");
    let _ = std::fs::remove_dir(&probe);
    if std::fs::create_dir(&probe).is_err() {
        return false;
    }
    let _ = std::fs::remove_dir(&probe);
    true
}
