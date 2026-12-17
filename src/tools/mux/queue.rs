//! The integration queue: each project's `integration` branch, in a worktree of
//! its own, takes the sessions' branches one by one (first asked, first merged), each
//! only if the project still builds and passes its tests. Never pushed; merged into your
//! branch only by your click.

use std::{
    path::{Path, PathBuf},
    sync::{atomic::{AtomicU32, Ordering}, mpsc},
    time::Duration,
};

use crate::git::{self, Integration};

use super::{coord::MergeRequest, project};

pub const BRANCH: &str = "integration";
/// Its name in 0.2: renamed on first use.
const OLD_BRANCH: &str = "akolade/integration";
/// Set on the branch the queue made (`git config branch.integration.multiplexeur`): a
/// branch `integration` of the user's own is never taken for it.
const MARK: &str = "branch.integration.multiplexeur";
/// Where the branch was before the merge being tried; found at the next one, Akolade quit meanwhile.
const BEFORE: &str = "refs/multiplexeur/avant-fusion";
/// A build and its tests, at most: a test that never ends must not hold the queue for good.
const CHECK_LIMIT: Duration = Duration::from_secs(30 * 60);

fn has_branch(project: &Path, branch: &str) -> bool {
    git::git(project, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok()
}

pub fn dir(base: &Path, project: &Path) -> PathBuf {
    base.join(project::key(project)).join("integration")
}

/// The project's integration worktree, made on first use from its current HEAD.
pub fn prepare(base: &Path, project: &Path) -> Result<PathBuf, String> {
    let dir = dir(base, project);
    // 0.2's branch: renamed (its worktree follows), its config with it.
    if has_branch(project, OLD_BRANCH) && !has_branch(project, BRANCH) {
        git::git(project, &["branch", "-m", OLD_BRANCH, BRANCH])?;
        git::git(project, &["config", MARK, "true"])?;
    }
    if dir.join(".git").exists() {
        return Ok(dir);
    }
    if has_branch(project, BRANCH) && git::git(project, &["config", "--get", MARK]).is_err() {
        return Err(format!("ce dépôt a déjà une branche « {BRANCH} » à vous : renommez-la pour utiliser la file d'intégration."));
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    git::worktree_add(project, &dir, BRANCH)?;
    git::git(project, &["config", MARK, "true"])?;
    crate::trust::link(&dir, project);
    Ok(dir)
}

/// Merges `req`'s branch into the integration worktree `dir`, then runs `check` there
/// (build and tests: Ok(summary) or Err(output)). Kept only if both pass; else the
/// worktree is back where it was. (merged, report for the session and the panel).
pub fn integrate(dir: &Path, req: &MergeRequest, name: &str, check: impl Fn(&Path) -> Result<String, String>) -> (bool, String) {
    // Its files as committed (the last tests may have changed some), without a merge cut short.
    let back = |to: &str| git::git(dir, &["reset", "--hard", "-q", to]).and_then(|_| git::git(dir, &["clean", "-fdq"]));
    let before = git::git(dir, &["rev-parse", "--verify", "--quiet", BEFORE]).or_else(|_| git::git(dir, &["rev-parse", "HEAD"])).map(|h| h.trim().to_string());
    let before = match before.and_then(|b| back(&b).and_then(|_| git::git(dir, &["update-ref", BEFORE, &b])).map(|_| b)) {
        Ok(b) => b,
        Err(e) => return (false, format!("La branche {BRANCH} n'a pas pu être préparée : {e}")),
    };
    let done = try_merge(dir, req, name, check, || _ = back(&before));
    let _ = git::git(dir, &["update-ref", "-d", BEFORE]);
    done
}

fn try_merge(dir: &Path, req: &MergeRequest, name: &str, check: impl Fn(&Path) -> Result<String, String>, undo: impl Fn()) -> (bool, String) {
    let message = format!("Fusion de {} ({name}) : {}", req.branch, req.summary);
    match git::merge(dir, &req.branch, &message) {
        Integration::Conflict(files) => {
            return (false, format!("Conflit avec {BRANCH} sur : {}. Rien n'a été fusionné. Dans ton worktree : `git merge {BRANCH}` (ou `git rebase {BRANCH}`), résous les conflits, commite, puis request_merge à nouveau.", files.join(", ")));
        }
        Integration::Failed(e) => return (false, format!("La fusion n'a pas pu se faire : {e}")),
        Integration::Done => {}
    }
    match check(dir) {
        Ok(summary) => (true, format!("Fusionnée dans {BRANCH}. {summary}")),
        Err(output) => {
            // Undone: the integration branch stays as it was before this merge.
            undo();
            (false, format!("Build ou tests en échec après la fusion : rien n'a été gardé. Corrige dans ton worktree (en partant de {BRANCH} si besoin), commite, puis request_merge à nouveau.\n\n{output}"))
        }
    }
}

/// `run`, then whether it passed `limit` (`stop` is called then: it must make `run` return).
fn within<T>(limit: Duration, stop: impl Fn() + Send, run: impl FnOnce() -> T) -> (T, bool) {
    let (done, ended) = mpsc::channel::<()>();
    std::thread::scope(|s| {
        let watch = s.spawn(move || {
            let late = ended.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout);
            if late {
                stop();
            }
            late
        });
        let out = run();
        drop(done);
        (out, watch.join().unwrap_or(false))
    })
}

/// The project's own build and tests, as the Tests tool runs them (cargo, go, pytest, jest, vitest).
pub fn project_check(dir: &Path) -> Result<String, String> {
    use crate::tools::tests::{Status, detect, execute};
    let Some(runner) = detect(dir) else {
        // shortcut: nothing to run is not a failure; a project without tests is merged unchecked (said so).
        return Ok("Aucun test détecté dans le projet : la fusion n'a pas été vérifiée.".into());
    };
    let pid = AtomicU32::new(0);
    let (report, late) = within(CHECK_LIMIT, || crate::platform::kill_tree(pid.load(Ordering::Relaxed)), || execute(runner, dir, &[], &pid));
    if late {
        return Err(format!("{} : arrêtés après {} minutes sans avoir fini.", runner.label(), CHECK_LIMIT.as_secs() / 60));
    }
    // Each failure with its first lines (the panic's place, then what was expected).
    let failed: Vec<String> = report.tests.iter().filter(|t| t.status == Status::Failed).map(|t| format!("- {} : {}", t.name, t.message.lines().take(4).collect::<Vec<_>>().join(" "))).collect();
    match (report.error, failed.is_empty()) {
        (Some(e), _) => Err(format!("{} :\n{e}", runner.label())),
        (None, false) => Err(format!("{} : {} en échec\n{}", runner.label(), crate::ui::plural(failed.len(), "test"), failed.join("\n"))),
        (None, true) => Ok(format!("{} : {} réussis.", runner.label(), crate::ui::plural(report.tests.len(), "test"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branches_join_integration_in_order_and_a_breaking_one_is_refused() {
        if !git::installed() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("akolade-mux-queue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (repo, base) = (tmp.join("projet"), tmp.join("worktrees"));
        std::fs::create_dir_all(&repo).unwrap();
        let g = |root: &Path, args: &[&str]| git::git(root, args).unwrap();
        g(&repo, &["init", "-q", "-b", "main"]);
        g(&repo, &["config", "user.email", "t@e.st"]);
        g(&repo, &["config", "user.name", "T"]);
        std::fs::write(repo.join("calc.txt"), "1+1=2\n").unwrap();
        g(&repo, &["add", "."]);
        g(&repo, &["commit", "-qm", "init"]);
        // The project's "tests": every line of calc.txt must be right.
        let check = |dir: &Path| {
            let text = std::fs::read_to_string(dir.join("calc.txt")).unwrap_or_default();
            match text.lines().find(|l| l.contains("=5")) {
                Some(bad) => Err(format!("faux : {bad}")),
                None => Ok(format!("{} lignes justes.", text.lines().count())),
            }
        };
        let session = |name: &str, line: &str| {
            let wt = super::super::worktree::create(&base, &repo, name, &super::super::worktree::branch_for(name)).unwrap();
            std::fs::write(wt.join(format!("{name}.txt")), line).unwrap();
            g(&wt, &["add", "."]);
            g(&wt, &["-c", "user.name=T", "-c", "user.email=t@e.st", "commit", "-qm", name]);
            MergeRequest { session: name.into(), branch: super::super::worktree::branch_for(name), summary: format!("travail de {name}"), at: 0 }
        };
        let (a, b) = (session("a", "a"), session("b", "b"));
        let dir = prepare(&base, &repo).unwrap();
        assert_eq!(prepare(&base, &repo).unwrap(), dir, "made once");
        assert!(integrate(&dir, &a, "a", check).0);
        assert!(integrate(&dir, &b, "b", check).0);
        let log = g(&dir, &["log", "--format=%s", "-3"]);
        assert!(log.starts_with("Fusion de session/b") && log.contains("session/a"), "in order: {log}");
        // A branch that breaks the tests: refused, the integration branch unchanged.
        let wt = super::super::worktree::create(&base, &repo, "c", "session/c").unwrap();
        std::fs::write(wt.join("calc.txt"), "1+1=2\n2+2=5\n").unwrap();
        g(&wt, &["-c", "user.name=T", "-c", "user.email=t@e.st", "commit", "-qam", "c"]);
        let head = g(&dir, &["rev-parse", "HEAD"]);
        let c = MergeRequest { session: "c".into(), branch: "session/c".into(), summary: "calculs".into(), at: 0 };
        let (merged, report) = integrate(&dir, &c, "c", check);
        assert!(!merged && report.contains("faux : 2+2=5"), "{report}");
        assert_eq!(g(&dir, &["rev-parse", "HEAD"]), head, "nothing kept");
        // Akolade quit during the tests: the merge is there, not yet judged. Tried again, it still goes.
        g(&dir, &["update-ref", BEFORE, head.trim()]);
        g(&dir, &["-c", "user.name=T", "-c", "user.email=t@e.st", "merge", "-q", "--no-ff", "-m", "coupée", "session/c"]);
        assert!(!integrate(&dir, &c, "c", check).0);
        assert_eq!(g(&dir, &["rev-parse", "HEAD"]), head, "a merge cut short is not kept either");
        // Files its tests changed or made do not block the next branch.
        std::fs::write(dir.join("calc.txt"), "modifié par les tests\n").unwrap();
        std::fs::write(dir.join("sortie.txt"), "x").unwrap();
        // A conflict: refused too, nothing left behind.
        std::fs::write(wt.join("calc.txt"), "1+1=2\n3+3=6\n").unwrap();
        g(&wt, &["-c", "user.name=T", "-c", "user.email=t@e.st", "commit", "-qam", "c2"]);
        let wd = super::super::worktree::create(&base, &repo, "d", "session/d").unwrap();
        std::fs::write(wd.join("calc.txt"), "1+1=2\n4+4=8\n").unwrap();
        g(&wd, &["-c", "user.name=T", "-c", "user.email=t@e.st", "commit", "-qam", "d"]);
        assert!(integrate(&dir, &MergeRequest { branch: "session/c".into(), ..c.clone() }, "c", check).0);
        let (merged, report) = integrate(&dir, &MergeRequest { session: "d".into(), branch: "session/d".into(), summary: "d".into(), at: 0 }, "d", check);
        assert!(!merged && report.contains("Conflit") && report.contains("calc.txt"), "{report}");
        assert!(git::status(&dir).unwrap().changes.is_empty());
        // The user's branch never moved.
        assert_eq!(g(&repo, &["log", "--format=%s", "-1"]).trim(), "init");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_check_that_never_ends_is_stopped() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let run = || while !stop.load(Ordering::Relaxed) { std::thread::sleep(Duration::from_millis(5)) };
        assert!(within(Duration::from_millis(50), || stop.store(true, Ordering::Relaxed), run).1);
        assert_eq!(within(Duration::from_secs(60), || (), || 3), (3, false));
    }

    #[test]
    fn the_old_branch_is_renamed_and_a_branch_of_yours_is_never_taken() {
        if !git::installed() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("akolade-mux-queue-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (repo, base) = (tmp.join("projet"), tmp.join("worktrees"));
        std::fs::create_dir_all(&repo).unwrap();
        let g = |args: &[&str]| git::git(&repo, args).unwrap();
        g(&["init", "-q", "-b", "main"]);
        g(&["-c", "user.name=T", "-c", "user.email=t@e.st", "commit", "-q", "--allow-empty", "-m", "init"]);
        // 0.2: akolade/integration, checked out in its worktree.
        let dir = dir(&base, &repo);
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        git::worktree_add(&repo, &dir, OLD_BRANCH).unwrap();
        assert_eq!(prepare(&base, &repo).unwrap(), dir);
        assert_eq!(git::git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap().trim(), BRANCH, "the worktree follows");
        assert!(!has_branch(&repo, OLD_BRANCH));
        // Its worktree gone (cleaned up): its branch is known again as the queue's.
        git::worktree_remove(&repo, &dir).unwrap();
        assert_eq!(prepare(&base, &repo).unwrap(), dir);
        // Another repository with an `integration` of its own: refused, untouched.
        let other = tmp.join("autre");
        std::fs::create_dir_all(&other).unwrap();
        let o = |args: &[&str]| git::git(&other, args).unwrap();
        o(&["init", "-q", "-b", "main"]);
        o(&["-c", "user.name=T", "-c", "user.email=t@e.st", "commit", "-q", "--allow-empty", "-m", "init"]);
        o(&["branch", BRANCH]);
        assert!(prepare(&base, &other).unwrap_err().contains("à vous"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
