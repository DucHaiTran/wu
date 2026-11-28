use crate::{
    MergeSource,
    git_graph::{GitGraph, GraphViewOptions},
    git_panel::GitPanel,
    merge_into_current_branch,
};
use anyhow::{Context as _, Result, anyhow};
use askpass::AskPassDelegate;
use collections::{HashMap, HashSet};
use editor::Editor;
use futures::channel::oneshot;
use git::{
    Oid,
    repository::{FetchOptions, InitialGraphCommitData, PushOptions, Remote},
};
use git_ui_core::{askpass_modal::AskPassModal, notifications::show_error_toast};
use gpui::{
    AsyncWindowContext, ClickEvent, ClipboardItem, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, PromptButton, PromptLevel, Task, WeakEntity,
};
use i18n::t;
use menu::{Cancel, Confirm};
use notifications::status_toast::StatusToast;
use project::{Project, git_store::Repository};
use remote::{Interactive, RemoteConnection};
use smallvec::SmallVec;
use std::sync::Arc;
use ui::{Checkbox, ContextMenu, ContextMenuEntry, TintColor, ToggleState, Tooltip, prelude::*};
use util::{
    ResultExt as _,
    command::{Stdio, new_command},
    paths::PathStyle,
};
use workspace::{ModalView, Workspace};

fn git_args<const N: usize>(args: [&str; N]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

/// The result of a git command, which a caller may treat as a failure or not.
pub(crate) struct GitOutput {
    pub(crate) success: bool,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Runs git in a repository, on this machine or over the project's SSH connection.
///
/// Wu's own git operations go through the repository, which over SSH asks the remote server.
/// The Git Graph needs commands the remote server doesn't offer, so over SSH it runs git through
/// the same connection the terminal uses instead.
#[derive(Clone)]
pub(crate) struct GitRunner {
    work_directory: String,
    remote: Option<Arc<dyn RemoteConnection>>,
}

impl GitRunner {
    pub(crate) fn new(
        repository: &Repository,
        project: &Project,
        cx: &App,
    ) -> Result<Self, SharedString> {
        let work_directory = repository
            .work_directory_abs_path
            .to_string_lossy()
            .into_owned();
        let Some(client) = project.remote_client() else {
            return Ok(Self {
                work_directory,
                remote: None,
            });
        };
        let client = client.read(cx);
        if client.path_style() == PathStyle::Windows {
            return Err(t!(
                "The Git Graph can't run git on remote Windows machines yet."
            ));
        }
        let Some(connection) = client.remote_connection() else {
            return Err(t!("Connect to the remote machine first."));
        };
        Ok(Self {
            work_directory,
            remote: Some(connection),
        })
    }

    fn command(&self, args: Vec<String>) -> Result<util::command::Command> {
        // A command waiting for a password on a terminal it doesn't have would never finish.
        let env = HashMap::from_iter([("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())]);
        let mut command = match &self.remote {
            None => {
                let mut command = new_command("git");
                command
                    .current_dir(&self.work_directory)
                    .args(&args)
                    .envs(env);
                command
            }
            Some(connection) => {
                let template = connection.build_command(
                    Some("git".to_string()),
                    &args,
                    &env,
                    Some(self.work_directory.clone()),
                    None,
                    Interactive::No,
                )?;
                let mut command = new_command(template.program);
                command.args(template.args).envs(template.env);
                command
            }
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(command)
    }

    pub(crate) fn run(&self, args: Vec<String>, cx: &App) -> Task<Result<GitOutput>> {
        let command = self.command(args);
        cx.background_spawn(async move {
            let output = command?.output().await.context("Couldn't run git")?;
            Ok(GitOutput {
                success: output.status.success(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        })
    }

    /// Runs git and fails with git's own error message when it exits unsuccessfully.
    pub(crate) fn run_checked(&self, args: Vec<String>, cx: &App) -> Task<Result<String>> {
        let task = self.run(args, cx);
        cx.background_spawn(async move { checked_output(task.await?) })
    }

    /// Runs the commands one after another, stopping at the first failure. A command marked as
    /// allowed to fail (such as unsetting a value that may not be set) never stops the sequence.
    pub(crate) fn run_sequence(
        &self,
        commands: Vec<(Vec<String>, bool)>,
        cx: &App,
    ) -> Task<Result<()>> {
        let commands = commands
            .into_iter()
            .map(|(args, allow_failure)| (self.command(args), allow_failure))
            .collect::<Vec<_>>();
        cx.background_spawn(async move {
            for (command, allow_failure) in commands {
                let output = command?.output().await.context("Couldn't run git")?;
                let output = GitOutput {
                    success: output.status.success(),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                };
                if !allow_failure {
                    checked_output(output)?;
                }
            }
            Ok(())
        })
    }
}

fn checked_output(output: GitOutput) -> Result<String> {
    if output.success {
        return Ok(output.stdout);
    }
    let message = if output.stderr.trim().is_empty() {
        output.stdout
    } else {
        output.stderr
    };
    Err(anyhow!("{}", message.trim()))
}

/// Every commit's author, for the Git Graph's author filter.
pub(crate) fn load_commit_authors(
    runner: &GitRunner,
    cx: &App,
) -> Task<Result<Vec<(Oid, SharedString)>>> {
    let task = runner.run_checked(
        git_args([
            "log",
            "--format=%H%x09%aN",
            "--ignore-missing",
            "--branches",
            "--remotes",
            "--tags",
            "HEAD",
            "--",
        ]),
        cx,
    );
    cx.background_spawn(async move { Ok(parse_commit_authors(&task.await?)) })
}

/// The commits that only reflogs still mention, such as ones left behind by a reset or a rebase,
/// newest first and each before its parents.
pub(crate) fn load_reflog_commits(
    runner: &GitRunner,
    cx: &App,
) -> Task<Result<Vec<Arc<InitialGraphCommitData>>>> {
    let task = runner.run_checked(
        git_args([
            "log",
            "--date-order",
            "--format=%H %P",
            "--ignore-missing",
            "--reflog",
            "--not",
            "--branches",
            "--remotes",
            "--tags",
            "HEAD",
            "--",
        ]),
        cx,
    );
    cx.background_spawn(async move { Ok(parse_commit_parents(&task.await?)) })
}

fn parse_commit_parents(output: &str) -> Vec<Arc<InitialGraphCommitData>> {
    output
        .lines()
        .filter_map(|line| {
            let mut shas = line.split_whitespace().map(|sha| sha.parse::<Oid>());
            let sha = shas.next()?.ok()?;
            let parents = shas.collect::<Result<SmallVec<[Oid; 1]>, _>>().ok()?;
            Some(Arc::new(InitialGraphCommitData {
                sha,
                parents,
                ref_names: Vec::new(),
            }))
        })
        .collect()
}

fn parse_commit_authors(output: &str) -> Vec<(Oid, SharedString)> {
    let mut names: HashMap<&str, SharedString> = HashMap::default();
    output
        .lines()
        .filter_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            let oid = sha.parse::<Oid>().ok()?;
            let name = names
                .entry(name)
                .or_insert_with(|| SharedString::from(name.to_string()))
                .clone();
            Some((oid, name))
        })
        .collect()
}

/// A ref decorating a commit in the Git Graph.
#[derive(Clone)]
pub(crate) enum GraphRef {
    LocalBranch(SharedString),
    RemoteBranch {
        full_name: SharedString,
        remote: SharedString,
        branch: SharedString,
    },
    Tag(SharedString),
}

/// Tells branches, remote branches and tags apart in a decoration from git's `%D` format.
pub(crate) fn classify_ref(decoration: &str, repository: &Repository) -> Option<GraphRef> {
    if let Some(tag) = decoration.strip_prefix("tag: ") {
        return (!tag.is_empty()).then(|| GraphRef::Tag(tag.to_string().into()));
    }
    let name = decoration.strip_prefix("HEAD -> ").unwrap_or(decoration);
    if name.is_empty() || name == "HEAD" {
        return None;
    }
    let branches = &repository.branch_list;
    if branches
        .iter()
        .any(|branch| !branch.is_remote() && branch.name() == name)
    {
        return Some(GraphRef::LocalBranch(name.to_string().into()));
    }
    let remote_names = branches
        .iter()
        .filter_map(|branch| branch.remote_name())
        .collect::<HashSet<_>>();
    // Local branch names may contain slashes too, so only a known remote's name makes it remote.
    if let Some((remote, branch)) = name.split_once('/')
        && remote_names.contains(remote)
    {
        // `origin/HEAD` only points at another remote branch.
        if branch == "HEAD" {
            return None;
        }
        return Some(GraphRef::RemoteBranch {
            full_name: name.to_string().into(),
            remote: remote.to_string().into(),
            branch: branch.to_string().into(),
        });
    }
    Some(GraphRef::LocalBranch(name.to_string().into()))
}

/// Whether a decoration names a remote branch, including a remote's `HEAD`.
pub(crate) fn is_remote_decoration(decoration: &str, remote_names: &HashSet<String>) -> bool {
    if decoration.starts_with("tag: ") || decoration.starts_with("HEAD") {
        return false;
    }
    decoration
        .split_once('/')
        .is_some_and(|(remote, _)| remote_names.contains(remote))
}

pub(crate) struct CommitMenuTarget {
    pub(crate) sha: Oid,
    pub(crate) subject: Option<SharedString>,
    pub(crate) parents: SmallVec<[Oid; 1]>,
}

/// Runs the Git Graph's git operations for one repository and reports how they went.
#[derive(Clone)]
pub(crate) struct GraphActions {
    pub(crate) repository: WeakEntity<Repository>,
    pub(crate) workspace: WeakEntity<Workspace>,
    pub(crate) graph: WeakEntity<GitGraph>,
    pub(crate) runner: Result<GitRunner, SharedString>,
}

impl GraphActions {
    fn runner(&self) -> Result<GitRunner> {
        self.runner.clone().map_err(|message| anyhow!("{message}"))
    }

    pub(crate) fn reload_graph(&self, cx: &mut App) {
        self.graph
            .update(cx, |graph, cx| graph.reload(cx))
            .log_err();
    }

    fn show_message(&self, message: SharedString, cx: &mut App) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            let toast = StatusToast::new(message, cx, |this, _| {
                this.icon(
                    Icon::new(IconName::GitBranch)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
            });
            workspace.toggle_status_toast(toast, cx);
        });
    }

    fn show_error(&self, operation: &'static str, error: anyhow::Error, cx: &mut App) {
        if let Some(workspace) = self.workspace.upgrade() {
            show_error_toast(workspace, operation, error, cx);
        }
    }

    fn complete(
        &self,
        operation: &'static str,
        result: Result<()>,
        success_message: Option<SharedString>,
        cx: &mut App,
    ) {
        self.reload_graph(cx);
        match result {
            Ok(()) => {
                if let Some(message) = success_message {
                    self.show_message(message, cx);
                }
            }
            Err(error) => self.show_error(operation, error, cx),
        }
    }

    /// Runs `work`, then reloads the graph and shows its outcome. `operation` names the git
    /// command in the failure message ("git {operation} failed").
    fn spawn_operation<F>(
        &self,
        operation: &'static str,
        success_message: Option<SharedString>,
        window: &mut Window,
        cx: &mut App,
        work: F,
    ) where
        F: AsyncFnOnce(&mut AsyncWindowContext) -> Result<()> + 'static,
    {
        let this = self.clone();
        window
            .spawn(cx, async move |cx| {
                let result = work(cx).await;
                cx.update(|_, cx| this.complete(operation, result, success_message, cx))
                    .log_err();
            })
            .detach();
    }

    fn run_git(
        &self,
        operation: &'static str,
        args: Vec<String>,
        success_message: Option<SharedString>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let this = self.clone();
        self.spawn_operation(operation, success_message, window, cx, async move |cx| {
            this.git(args, cx).await.map(|_| ())
        });
    }

    async fn git(&self, args: Vec<String>, cx: &mut AsyncWindowContext) -> Result<String> {
        let runner = self.runner()?;
        cx.update(|_, cx| runner.run_checked(args, cx))?.await
    }

    async fn repository_job<T: 'static>(
        &self,
        cx: &mut AsyncWindowContext,
        start: impl FnOnce(&mut Repository, &mut Context<Repository>) -> oneshot::Receiver<Result<T>>,
    ) -> Result<T> {
        let repository = self
            .repository
            .upgrade()
            .context("The repository is no longer open")?;
        let receiver = cx.update(|_, cx| repository.update(cx, start))?;
        receiver
            .await
            .map_err(|_| anyhow!("{}", t!("Operation was canceled")))?
    }

    fn askpass(
        &self,
        operation: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) -> AskPassDelegate {
        let workspace = self.workspace.clone();
        let window_handle = window.window_handle();
        AskPassDelegate::new_with_cancellation(
            &mut cx.to_async(),
            move |prompt, tx, cancellation, cx| {
                window_handle
                    .update(cx, |_, window, cx| {
                        workspace.update(cx, |workspace, cx| {
                            workspace.toggle_modal(window, cx, |window, cx| {
                                AskPassModal::new(
                                    operation.clone(),
                                    prompt.into(),
                                    tx,
                                    cancellation,
                                    window,
                                    cx,
                                )
                            });
                        })
                    })
                    .ok();
            },
        )
    }

    async fn push(
        &self,
        source: String,
        destination: String,
        remote: SharedString,
        options: Option<PushOptions>,
        askpass: AskPassDelegate,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let repository = self
            .repository
            .upgrade()
            .context("The repository is no longer open")?;
        let receiver = cx.update(|_, cx| {
            repository.update(cx, |repository, cx| {
                repository.push(
                    source.into(),
                    destination.into(),
                    remote,
                    options,
                    askpass,
                    cx,
                )
            })
        })?;
        receiver
            .await
            .map_err(|_| anyhow!("{}", t!("Operation was canceled")))??;
        Ok(())
    }

    fn current_branch(&self, cx: &App) -> Option<SharedString> {
        let repository = self.repository.upgrade()?;
        let repository = repository.read(cx);
        repository
            .branch
            .as_ref()
            .map(|branch| SharedString::from(branch.name().to_string()))
    }

    fn current_branch_label(&self, cx: &App) -> SharedString {
        self.current_branch(cx)
            .unwrap_or_else(|| t!("the detached HEAD"))
    }

    /// The remote and branch that a local branch tracks.
    fn upstream_of(&self, branch: &str, cx: &App) -> Option<(SharedString, SharedString)> {
        let repository = self.repository.upgrade()?;
        let repository = repository.read(cx);
        let upstream = repository
            .branch_list
            .iter()
            .find(|candidate| !candidate.is_remote() && candidate.name() == branch)?
            .upstream
            .as_ref()?;
        let remote = upstream.remote_name()?;
        let remote_branch = upstream
            .ref_name
            .strip_prefix("refs/remotes/")?
            .strip_prefix(remote)?
            .strip_prefix('/')?;
        Some((remote.to_string().into(), remote_branch.to_string().into()))
    }

    fn with_remotes(
        &self,
        window: &mut Window,
        cx: &mut App,
        then: impl FnOnce(Vec<SharedString>, &mut Window, &mut App) + 'static,
    ) {
        let Some(repository) = self.repository.upgrade() else {
            return;
        };
        let receiver = repository.update(cx, |repository, _| repository.get_remotes(None, false));
        window
            .spawn(cx, async move |cx| {
                let remotes = match receiver.await {
                    Ok(Ok(remotes)) => remotes.into_iter().map(|remote| remote.name).collect(),
                    Ok(Err(error)) => {
                        log::error!("couldn't list the remotes: {error:#}");
                        Vec::new()
                    }
                    Err(_) => Vec::new(),
                };
                cx.update(|window, cx| then(remotes, window, cx)).log_err();
            })
            .detach();
    }

    fn open_dialog(
        &self,
        spec: DialogSpec,
        on_confirm: impl FnOnce(DialogValues, &mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    GitActionDialog::new(spec, Box::new(on_confirm), window, cx)
                });
            })
            .log_err();
    }

    fn confirm(
        &self,
        message: SharedString,
        detail: Option<SharedString>,
        confirm_label: SharedString,
        on_confirm: impl FnOnce(&mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            detail.as_deref(),
            &[
                PromptButton::new(confirm_label),
                PromptButton::cancel(t!("Cancel")),
            ],
            cx,
        );
        window
            .spawn(cx, async move |cx| {
                if answer.await.ok() == Some(0) {
                    cx.update(|window, cx| on_confirm(window, cx)).log_err();
                }
            })
            .detach();
    }
}

pub(crate) fn stash_name(index: usize) -> String {
    format!("stash@{{{index}}}")
}

fn default_remote_index(remotes: &[SharedString], preferred: Option<&str>) -> usize {
    preferred
        .and_then(|preferred| {
            remotes
                .iter()
                .position(|remote| remote.as_ref() == preferred)
        })
        .or_else(|| {
            remotes
                .iter()
                .position(|remote| remote.as_ref() == "origin")
        })
        .unwrap_or(0)
}

// Commit actions.
impl GraphActions {
    fn add_tag(&self, sha: Oid, window: &mut Window, cx: &mut App) {
        let this = self.clone();
        self.with_remotes(window, cx, move |remotes, window, cx| {
            let mut push_options = vec![t!("Don't Push")];
            push_options.extend(
                remotes
                    .iter()
                    .map(|remote| t!("Push to {remote}", remote = remote)),
            );
            let spec = DialogSpec {
                title: t!("Add Tag to {sha}", sha = sha.display_short()),
                message: None,
                fields: vec![
                    DialogField::text(t!("Name"), String::new()),
                    DialogField::choice(t!("Type"), vec![t!("Annotated"), t!("Lightweight")], 0),
                    DialogField::optional_text(t!("Message"), String::new()),
                    DialogField::choice(t!("Push"), push_options, 0),
                ],
                confirm_label: t!("Add Tag"),
                destructive: false,
            };
            let actions = this.clone();
            this.open_dialog(
                spec,
                move |values, window, cx| {
                    let name = values.text(0);
                    let annotated = values.choice(1) == 0;
                    let message = values.text(2);
                    let push_remote = values
                        .choice(3)
                        .checked_sub(1)
                        .and_then(|index| remotes.get(index).cloned());
                    let mut args = vec!["tag".to_string()];
                    if annotated {
                        // An annotated tag needs a message; without one git would wait for an editor.
                        let message = if message.is_empty() {
                            name.clone()
                        } else {
                            message
                        };
                        args.extend(["-a".to_string(), "-m".to_string(), message]);
                    }
                    args.extend([name.clone(), sha.to_string()]);
                    let askpass = push_remote
                        .is_some()
                        .then(|| actions.askpass("git push".into(), window, cx));
                    let success = t!("Added tag {tag}", tag = name);
                    let worker = actions.clone();
                    actions.spawn_operation("tag", Some(success), window, cx, async move |cx| {
                        worker.git(args, cx).await?;
                        if let (Some(remote), Some(askpass)) = (push_remote, askpass) {
                            let tag_ref = format!("refs/tags/{name}");
                            worker
                                .push(tag_ref.clone(), tag_ref, remote, None, askpass, cx)
                                .await?;
                        }
                        Ok(())
                    });
                },
                window,
                cx,
            );
        });
    }

    fn create_branch(
        &self,
        start_point: String,
        label: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        let spec = DialogSpec {
            title: t!("Create Branch at {target}", target = label),
            message: None,
            fields: vec![
                DialogField::text(t!("Name"), String::new()),
                DialogField::checkbox(t!("Check out the new branch"), true),
            ],
            confirm_label: t!("Create Branch"),
            destructive: false,
        };
        let actions = self.clone();
        self.open_dialog(
            spec,
            move |values, window, cx| {
                let name = values.text(0);
                let args = if values.checked(1) {
                    vec!["checkout".into(), "-b".into(), name.clone(), start_point]
                } else {
                    vec!["branch".into(), name.clone(), start_point]
                };
                actions.run_git(
                    "branch",
                    args,
                    Some(t!("Created branch {branch}", branch = name)),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn cherry_pick(&self, sha: Oid, window: &mut Window, cx: &mut App) {
        let actions = self.clone();
        self.confirm(
            t!(
                "Cherry-pick {sha} onto {branch}?",
                sha = sha.display_short(),
                branch = self.current_branch_label(cx)
            ),
            Some(t!(
                "A new commit with its changes is added to the current branch."
            )),
            t!("Cherry-pick"),
            move |_, cx| {
                merge_into_current_branch(
                    MergeSource::Commit(sha),
                    actions.repository.clone(),
                    actions.workspace.clone(),
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn checkout_commit(&self, sha: Oid, window: &mut Window, cx: &mut App) {
        let actions = self.clone();
        self.confirm(
            t!("Check out commit {sha}?", sha = sha.display_short()),
            Some(t!(
                "HEAD will be detached: new commits won't belong to any branch until you create one."
            )),
            t!("Check Out"),
            move |window, cx| {
                actions.run_git(
                    "checkout",
                    vec!["checkout".into(), sha.to_string()],
                    Some(t!("Checked out {sha}", sha = sha.display_short())),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn revert(&self, sha: Oid, parents: SmallVec<[Oid; 1]>, window: &mut Window, cx: &mut App) {
        let success = Some(t!("Reverted {sha}", sha = sha.display_short()));
        if parents.len() > 1 {
            let spec = DialogSpec {
                title: t!("Revert Merge Commit {sha}", sha = sha.display_short()),
                message: Some(t!(
                    "Choose the parent whose side of the merge is kept. The changes brought in from the other parents are undone."
                )),
                fields: vec![DialogField::choice(
                    t!("Keep"),
                    parents
                        .iter()
                        .enumerate()
                        .map(|(index, parent)| {
                            t!(
                                "Parent {number}: {sha}",
                                number = index + 1,
                                sha = parent.display_short()
                            )
                        })
                        .collect(),
                    0,
                )],
                confirm_label: t!("Revert"),
                destructive: false,
            };
            let actions = self.clone();
            self.open_dialog(
                spec,
                move |values, window, cx| {
                    let mainline = (values.choice(0) + 1).to_string();
                    actions.run_git(
                        "revert",
                        vec![
                            "revert".into(),
                            "--no-edit".into(),
                            "-m".into(),
                            mainline,
                            sha.to_string(),
                        ],
                        success,
                        window,
                        cx,
                    );
                },
                window,
                cx,
            );
            return;
        }
        let actions = self.clone();
        self.confirm(
            t!("Revert commit {sha}?", sha = sha.display_short()),
            Some(t!(
                "A new commit that undoes its changes is added to the current branch."
            )),
            t!("Revert"),
            move |window, cx| {
                actions.run_git(
                    "revert",
                    vec!["revert".into(), "--no-edit".into(), sha.to_string()],
                    success,
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn drop_commit(&self, sha: Oid, window: &mut Window, cx: &mut App) {
        let actions = self.clone();
        self.confirm(
            t!("Drop commit {sha}?", sha = sha.display_short()),
            Some(t!(
                "The commit is removed from the current branch, and the commits after it are rebased onto its parent."
            )),
            t!("Drop Commit"),
            move |window, cx| {
                let worker = actions.clone();
                actions.spawn_operation(
                    "rebase",
                    Some(t!("Dropped {sha}", sha = sha.display_short())),
                    window,
                    cx,
                    async move |cx| {
                        let runner = worker.runner()?;
                        let is_ancestor = cx
                            .update(|_, cx| {
                                runner.run(
                                    vec![
                                        "merge-base".into(),
                                        "--is-ancestor".into(),
                                        sha.to_string(),
                                        "HEAD".into(),
                                    ],
                                    cx,
                                )
                            })?
                            .await?;
                        // Rebasing onto a commit outside the current branch would rewrite unrelated history.
                        if !is_ancestor.success {
                            return Err(anyhow!(
                                "{}",
                                t!("Only commits on the current branch can be dropped.")
                            ));
                        }
                        worker
                            .git(
                                vec![
                                    "rebase".into(),
                                    "--onto".into(),
                                    format!("{sha}^"),
                                    sha.to_string(),
                                ],
                                cx,
                            )
                            .await
                            .map(|_| ())
                    },
                );
            },
            window,
            cx,
        );
    }

    fn merge(&self, target: SharedString, label: SharedString, window: &mut Window, cx: &mut App) {
        let actions = self.clone();
        self.confirm(
            t!(
                "Merge {target} into {branch}?",
                target = label,
                branch = self.current_branch_label(cx)
            ),
            None,
            t!("Merge"),
            move |_, cx| {
                merge_into_current_branch(
                    MergeSource::Branch(target),
                    actions.repository.clone(),
                    actions.workspace.clone(),
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn rebase(&self, target: String, label: SharedString, window: &mut Window, cx: &mut App) {
        let actions = self.clone();
        let branch = self.current_branch_label(cx);
        self.confirm(
            t!("Rebase {branch} on {target}?", branch = branch, target = label),
            Some(t!(
                "If the rebase stops on conflicts, resolve them in the Git panel and run git rebase --continue."
            )),
            t!("Rebase"),
            move |window, cx| {
                actions.run_git(
                    "rebase",
                    vec!["rebase".into(), target],
                    Some(t!("Rebased {branch} on {target}", branch = branch, target = label)),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn reset(&self, sha: Oid, window: &mut Window, cx: &mut App) {
        let spec = DialogSpec {
            title: t!(
                "Reset {branch} to {sha}",
                branch = self.current_branch_label(cx),
                sha = sha.display_short()
            ),
            message: None,
            fields: vec![DialogField::choice(
                t!("Mode"),
                vec![
                    t!("Soft: keep all changes, staged"),
                    t!("Mixed: keep all changes, unstaged"),
                    t!("Hard: discard all changes"),
                ],
                1,
            )],
            confirm_label: t!("Reset"),
            destructive: true,
        };
        let actions = self.clone();
        self.open_dialog(
            spec,
            move |values, window, cx| {
                let mode = match values.choice(0) {
                    0 => "--soft",
                    2 => "--hard",
                    _ => "--mixed",
                };
                actions.run_git(
                    "reset",
                    vec!["reset".into(), mode.into(), sha.to_string()],
                    Some(t!("Reset to {sha}", sha = sha.display_short())),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }
}

// Branch and tag actions.
impl GraphActions {
    fn checkout_branch(&self, branch: SharedString, window: &mut Window, cx: &mut App) {
        let this = self.clone();
        let name = branch.to_string();
        self.spawn_operation(
            "checkout",
            Some(t!("Checked out {branch}", branch = branch)),
            window,
            cx,
            async move |cx| {
                this.repository_job(cx, move |repository, _| repository.change_branch(name))
                    .await
            },
        );
    }

    fn rename_branch(&self, branch: SharedString, window: &mut Window, cx: &mut App) {
        let spec = DialogSpec {
            title: t!("Rename Branch {branch}", branch = branch),
            message: None,
            fields: vec![DialogField::text(t!("New name"), branch.to_string())],
            confirm_label: t!("Rename"),
            destructive: false,
        };
        let actions = self.clone();
        self.open_dialog(
            spec,
            move |values, window, cx| {
                let new_name = values.text(0);
                if new_name == branch.as_ref() {
                    return;
                }
                let worker = actions.clone();
                let old_name = branch.to_string();
                actions.spawn_operation(
                    "branch",
                    Some(t!(
                        "Renamed {branch} to {name}",
                        branch = branch,
                        name = new_name
                    )),
                    window,
                    cx,
                    async move |cx| {
                        worker
                            .repository_job(cx, move |repository, _| {
                                repository.rename_branch(old_name, new_name)
                            })
                            .await
                    },
                );
            },
            window,
            cx,
        );
    }

    fn delete_branch(&self, branch: SharedString, window: &mut Window, cx: &mut App) {
        let upstream = self.upstream_of(&branch, cx);
        let mut fields = vec![DialogField::checkbox(
            t!("Force delete, even if it isn't merged"),
            false,
        )];
        if let Some((remote, remote_branch)) = &upstream {
            fields.push(DialogField::checkbox(
                t!(
                    "Also delete {remote}/{branch} on the remote",
                    remote = remote,
                    branch = remote_branch
                ),
                false,
            ));
        }
        let spec = DialogSpec {
            title: t!("Delete Branch {branch}", branch = branch),
            message: None,
            fields,
            confirm_label: t!("Delete"),
            destructive: true,
        };
        let actions = self.clone();
        self.open_dialog(
            spec,
            move |values, window, cx| {
                let force = values.checked(0);
                let delete_upstream = upstream.filter(|_| values.checked(1));
                let askpass = delete_upstream
                    .is_some()
                    .then(|| actions.askpass("git push".into(), window, cx));
                let worker = actions.clone();
                let name = branch.to_string();
                actions.spawn_operation(
                    "branch",
                    Some(t!("Deleted branch {branch}", branch = branch)),
                    window,
                    cx,
                    async move |cx| {
                        worker
                            .repository_job(cx, move |repository, _| {
                                repository.delete_branch(false, name, force)
                            })
                            .await?;
                        if let (Some((remote, remote_branch)), Some(askpass)) =
                            (delete_upstream, askpass)
                        {
                            // Pushing nothing to a branch deletes it on the remote.
                            worker
                                .push(
                                    String::new(),
                                    remote_branch.to_string(),
                                    remote,
                                    None,
                                    askpass,
                                    cx,
                                )
                                .await?;
                        }
                        Ok(())
                    },
                );
            },
            window,
            cx,
        );
    }

    fn push_branch(&self, branch: SharedString, window: &mut Window, cx: &mut App) {
        let upstream = self.upstream_of(&branch, cx);
        let this = self.clone();
        self.with_remotes(window, cx, move |remotes, window, cx| {
            if remotes.is_empty() {
                this.show_message(t!("This repository has no remotes to push to."), cx);
                return;
            }
            let preferred = upstream.as_ref().map(|(remote, _)| remote.to_string());
            let spec = DialogSpec {
                title: t!("Push Branch {branch}", branch = branch),
                message: None,
                fields: vec![
                    DialogField::choice(
                        t!("Remote"),
                        remotes.clone(),
                        default_remote_index(&remotes, preferred.as_deref()),
                    ),
                    DialogField::checkbox(t!("Set upstream"), upstream.is_none()),
                    DialogField::checkbox(t!("Force push (with lease)"), false),
                ],
                confirm_label: t!("Push"),
                destructive: false,
            };
            let actions = this.clone();
            this.open_dialog(
                spec,
                move |values, window, cx| {
                    let Some(remote) = remotes.get(values.choice(0)).cloned() else {
                        return;
                    };
                    let set_upstream = values.checked(1);
                    let force = values.checked(2);
                    let options = if force {
                        Some(PushOptions::Force)
                    } else if set_upstream {
                        Some(PushOptions::SetUpstream)
                    } else {
                        None
                    };
                    let askpass = actions.askpass("git push".into(), window, cx);
                    let worker = actions.clone();
                    let name = branch.to_string();
                    actions.spawn_operation(
                        "push",
                        Some(t!(
                            "Pushed {branch} to {remote}",
                            branch = branch,
                            remote = remote
                        )),
                        window,
                        cx,
                        async move |cx| {
                            worker
                                .push(
                                    name.clone(),
                                    name.clone(),
                                    remote.clone(),
                                    options,
                                    askpass,
                                    cx,
                                )
                                .await?;
                            // Pushing supports one option at a time, so a forced push sets its upstream afterwards.
                            if force && set_upstream {
                                worker
                                    .git(
                                        vec![
                                            "branch".into(),
                                            format!("--set-upstream-to={remote}/{name}"),
                                            name,
                                        ],
                                        cx,
                                    )
                                    .await?;
                            }
                            Ok(())
                        },
                    );
                },
                window,
                cx,
            );
        });
    }

    fn checkout_remote_branch(
        &self,
        full_name: SharedString,
        branch: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        let spec = DialogSpec {
            title: t!("Check Out {branch}", branch = full_name),
            message: Some(t!(
                "A local branch that tracks it is created and checked out."
            )),
            fields: vec![DialogField::text(
                t!("Local branch name"),
                branch.to_string(),
            )],
            confirm_label: t!("Check Out"),
            destructive: false,
        };
        let actions = self.clone();
        self.open_dialog(
            spec,
            move |values, window, cx| {
                let name = values.text(0);
                actions.run_git(
                    "checkout",
                    vec![
                        "checkout".into(),
                        "-b".into(),
                        name.clone(),
                        "--track".into(),
                        full_name.to_string(),
                    ],
                    Some(t!("Checked out {branch}", branch = name)),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn delete_remote_branch(
        &self,
        full_name: SharedString,
        remote: SharedString,
        branch: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        let actions = self.clone();
        self.confirm(
            t!(
                "Delete {branch} on {remote}?",
                branch = branch,
                remote = remote
            ),
            Some(t!(
                "The branch is deleted on the remote for everyone who uses it."
            )),
            t!("Delete"),
            move |window, cx| {
                let askpass = actions.askpass("git push".into(), window, cx);
                let worker = actions.clone();
                actions.spawn_operation(
                    "push",
                    Some(t!("Deleted {branch}", branch = full_name)),
                    window,
                    cx,
                    async move |cx| {
                        // Pushing nothing to a branch deletes it on the remote.
                        worker
                            .push(String::new(), branch.to_string(), remote, None, askpass, cx)
                            .await
                    },
                );
            },
            window,
            cx,
        );
    }

    fn fetch_into_local_branch(
        &self,
        remote: SharedString,
        branch: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        let spec = DialogSpec {
            title: t!(
                "Fetch {remote}/{branch} into a Local Branch",
                remote = remote,
                branch = branch
            ),
            message: Some(t!(
                "The local branch must not be the one that's checked out."
            )),
            fields: vec![
                DialogField::text(t!("Local branch name"), branch.to_string()),
                DialogField::checkbox(t!("Force, even if it isn't a fast-forward"), false),
            ],
            confirm_label: t!("Fetch"),
            destructive: false,
        };
        let actions = self.clone();
        self.open_dialog(
            spec,
            move |values, window, cx| {
                let name = values.text(0);
                if actions.current_branch(cx).as_deref() == Some(name.as_str()) {
                    actions.show_message(
                        t!(
                            "Can't fetch into {branch} while it's checked out.",
                            branch = name
                        ),
                        cx,
                    );
                    return;
                }
                let mut args = vec!["fetch".to_string()];
                if values.checked(1) {
                    args.push("--force".into());
                }
                args.extend([remote.to_string(), format!("{branch}:{name}")]);
                actions.run_git(
                    "fetch",
                    args,
                    Some(t!(
                        "Fetched {remote}/{branch} into {name}",
                        remote = remote,
                        branch = branch,
                        name = name
                    )),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn pull_into_current_branch(
        &self,
        remote: SharedString,
        branch: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        let actions = self.clone();
        self.confirm(
            t!(
                "Pull {remote}/{branch} into {current}?",
                remote = remote,
                branch = branch,
                current = self.current_branch_label(cx)
            ),
            None,
            t!("Pull"),
            move |window, cx| {
                let askpass = actions.askpass("git pull".into(), window, cx);
                let worker = actions.clone();
                actions.spawn_operation(
                    "pull",
                    Some(t!(
                        "Pulled {remote}/{branch}",
                        remote = remote,
                        branch = branch
                    )),
                    window,
                    cx,
                    async move |cx| {
                        worker
                            .repository_job(cx, move |repository, cx| {
                                repository.pull(Some(branch), remote, false, askpass, cx)
                            })
                            .await
                            .map(|_| ())
                    },
                );
            },
            window,
            cx,
        );
    }

    fn delete_tag(&self, tag: SharedString, window: &mut Window, cx: &mut App) {
        let this = self.clone();
        self.with_remotes(window, cx, move |remotes, window, cx| {
            let mut remote_options = vec![t!("No")];
            remote_options.extend(
                remotes
                    .iter()
                    .map(|remote| t!("Also delete it on {remote}", remote = remote)),
            );
            let spec = DialogSpec {
                title: t!("Delete Tag {tag}", tag = tag),
                message: None,
                fields: vec![DialogField::choice(t!("On a remote"), remote_options, 0)],
                confirm_label: t!("Delete"),
                destructive: true,
            };
            let actions = this.clone();
            this.open_dialog(
                spec,
                move |values, window, cx| {
                    let remote = values
                        .choice(0)
                        .checked_sub(1)
                        .and_then(|index| remotes.get(index).cloned());
                    let askpass = remote
                        .is_some()
                        .then(|| actions.askpass("git push".into(), window, cx));
                    let worker = actions.clone();
                    let name = tag.to_string();
                    actions.spawn_operation(
                        "tag",
                        Some(t!("Deleted tag {tag}", tag = tag)),
                        window,
                        cx,
                        async move |cx| {
                            worker
                                .git(vec!["tag".into(), "-d".into(), name.clone()], cx)
                                .await?;
                            if let (Some(remote), Some(askpass)) = (remote, askpass) {
                                worker
                                    .push(
                                        String::new(),
                                        format!("refs/tags/{name}"),
                                        remote,
                                        None,
                                        askpass,
                                        cx,
                                    )
                                    .await?;
                            }
                            Ok(())
                        },
                    );
                },
                window,
                cx,
            );
        });
    }

    fn push_tag(&self, tag: SharedString, window: &mut Window, cx: &mut App) {
        let this = self.clone();
        self.with_remotes(window, cx, move |remotes, window, cx| {
            if remotes.is_empty() {
                this.show_message(t!("This repository has no remotes to push to."), cx);
                return;
            }
            let spec = DialogSpec {
                title: t!("Push Tag {tag}", tag = tag),
                message: None,
                fields: vec![DialogField::choice(
                    t!("Remote"),
                    remotes.clone(),
                    default_remote_index(&remotes, None),
                )],
                confirm_label: t!("Push"),
                destructive: false,
            };
            let actions = this.clone();
            this.open_dialog(
                spec,
                move |values, window, cx| {
                    let Some(remote) = remotes.get(values.choice(0)).cloned() else {
                        return;
                    };
                    let askpass = actions.askpass("git push".into(), window, cx);
                    let worker = actions.clone();
                    let tag_ref = format!("refs/tags/{tag}");
                    actions.spawn_operation(
                        "push",
                        Some(t!(
                            "Pushed tag {tag} to {remote}",
                            tag = tag,
                            remote = remote
                        )),
                        window,
                        cx,
                        async move |cx| {
                            worker
                                .push(tag_ref.clone(), tag_ref, remote, None, askpass, cx)
                                .await
                        },
                    );
                },
                window,
                cx,
            );
        });
    }

    pub(crate) fn fetch_all(&self, window: &mut Window, cx: &mut App) {
        let askpass = self.askpass("git fetch".into(), window, cx);
        let this = self.clone();
        self.spawn_operation(
            "fetch",
            Some(t!("Fetched from all remotes")),
            window,
            cx,
            async move |cx| {
                this.repository_job(cx, move |repository, cx| {
                    repository.fetch(FetchOptions::All, askpass, cx)
                })
                .await
                .map(|_| ())
            },
        );
    }

    fn fetch_remote(&self, remote: SharedString, window: &mut Window, cx: &mut App) {
        let askpass = self.askpass("git fetch".into(), window, cx);
        let this = self.clone();
        self.spawn_operation(
            "fetch",
            Some(t!("Fetched from {remote}", remote = remote)),
            window,
            cx,
            async move |cx| {
                this.repository_job(cx, move |repository, cx| {
                    repository.fetch(FetchOptions::Remote(Remote { name: remote }), askpass, cx)
                })
                .await
                .map(|_| ())
            },
        );
    }

    fn show_only_branch(&self, branch: SharedString, cx: &mut App) {
        self.graph
            .update(cx, |graph, cx| graph.show_only_branch(branch, cx))
            .log_err();
    }
}

// Stash and uncommitted changes actions.
impl GraphActions {
    fn apply_stash(&self, index: usize, pop: bool, window: &mut Window, cx: &mut App) {
        let actions = self.clone();
        let (message, label, operation) = if pop {
            (
                t!("Pop {stash}?", stash = stash_name(index)),
                t!("Pop"),
                "stash pop",
            )
        } else {
            (
                t!("Apply {stash}?", stash = stash_name(index)),
                t!("Apply"),
                "stash apply",
            )
        };
        let detail = pop.then(|| t!("The stash is removed once its changes are applied."));
        self.confirm(
            message,
            detail,
            label,
            move |window, cx| {
                let Some(repository) = actions.repository.upgrade() else {
                    return;
                };
                let task = repository.update(cx, |repository, cx| {
                    if pop {
                        repository.stash_pop(Some(index), cx)
                    } else {
                        repository.stash_apply(Some(index), cx)
                    }
                });
                let success = if pop {
                    t!("Popped {stash}", stash = stash_name(index))
                } else {
                    t!("Applied {stash}", stash = stash_name(index))
                };
                actions.spawn_operation(operation, Some(success), window, cx, async move |_| {
                    task.await
                });
            },
            window,
            cx,
        );
    }

    fn drop_stash(&self, index: usize, window: &mut Window, cx: &mut App) {
        let actions = self.clone();
        self.confirm(
            t!("Drop {stash}?", stash = stash_name(index)),
            Some(t!("Its changes are deleted.")),
            t!("Drop"),
            move |window, cx| {
                let worker = actions.clone();
                actions.spawn_operation(
                    "stash drop",
                    Some(t!("Dropped {stash}", stash = stash_name(index))),
                    window,
                    cx,
                    async move |cx| {
                        worker
                            .repository_job(cx, move |repository, cx| {
                                repository.stash_drop(Some(index), cx)
                            })
                            .await
                    },
                );
            },
            window,
            cx,
        );
    }

    fn branch_from_stash(&self, index: usize, window: &mut Window, cx: &mut App) {
        let spec = DialogSpec {
            title: t!("Create Branch from {stash}", stash = stash_name(index)),
            message: Some(t!(
                "The branch starts at the commit the stash was made on, and the stash's changes are applied to it."
            )),
            fields: vec![DialogField::text(t!("Name"), String::new())],
            confirm_label: t!("Create Branch"),
            destructive: false,
        };
        let actions = self.clone();
        self.open_dialog(
            spec,
            move |values, window, cx| {
                let name = values.text(0);
                actions.run_git(
                    "stash branch",
                    vec![
                        "stash".into(),
                        "branch".into(),
                        name.clone(),
                        stash_name(index),
                    ],
                    Some(t!("Created branch {branch}", branch = name)),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn stash_uncommitted_changes(&self, window: &mut Window, cx: &mut App) {
        let spec = DialogSpec {
            title: t!("Stash Uncommitted Changes"),
            message: None,
            fields: vec![
                DialogField::optional_text(t!("Message"), String::new()),
                DialogField::checkbox(t!("Include untracked files"), true),
            ],
            confirm_label: t!("Stash"),
            destructive: false,
        };
        let actions = self.clone();
        self.open_dialog(
            spec,
            move |values, window, cx| {
                let message = values.text(0);
                let mut args = vec!["stash".to_string(), "push".to_string()];
                if values.checked(1) {
                    args.push("--include-untracked".into());
                }
                if !message.is_empty() {
                    args.extend(["-m".to_string(), message]);
                }
                actions.run_git(
                    "stash",
                    args,
                    Some(t!("Stashed the uncommitted changes")),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn reset_uncommitted_changes(&self, window: &mut Window, cx: &mut App) {
        let spec = DialogSpec {
            title: t!("Reset Uncommitted Changes"),
            message: None,
            fields: vec![DialogField::choice(
                t!("Mode"),
                vec![
                    t!("Mixed: unstage the changes and keep them in the files"),
                    t!("Hard: discard all changes to tracked files"),
                ],
                0,
            )],
            confirm_label: t!("Reset"),
            destructive: true,
        };
        let actions = self.clone();
        self.open_dialog(
            spec,
            move |values, window, cx| {
                let mode = if values.choice(0) == 1 {
                    "--hard"
                } else {
                    "--mixed"
                };
                actions.run_git(
                    "reset",
                    vec!["reset".into(), mode.into(), "HEAD".into()],
                    Some(t!("Reset the uncommitted changes")),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn clean_untracked_files(&self, window: &mut Window, cx: &mut App) {
        let spec = DialogSpec {
            title: t!("Clean Untracked Files"),
            message: Some(t!("Untracked files are deleted. Ignored files are kept.")),
            fields: vec![DialogField::checkbox(
                t!("Also delete untracked folders"),
                false,
            )],
            confirm_label: t!("Clean"),
            destructive: true,
        };
        let actions = self.clone();
        self.open_dialog(
            spec,
            move |values, window, cx| {
                let mut args = vec!["clean".to_string(), "-f".to_string()];
                if values.checked(0) {
                    args.push("-d".into());
                }
                actions.run_git(
                    "clean",
                    args,
                    Some(t!("Deleted the untracked files")),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }
}

fn copy_entry(menu: ContextMenu, label: SharedString, text: String) -> ContextMenu {
    menu.entry(label, None, move |_, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
    })
}

/// Adds the Git Graph's operations on a commit to its context menu.
pub(crate) fn add_commit_actions(
    menu: ContextMenu,
    actions: GraphActions,
    target: CommitMenuTarget,
) -> ContextMenu {
    let sha = target.sha;
    let short_sha: SharedString = sha.display_short().into();
    let is_merge = target.parents.len() > 1;
    let has_parent = !target.parents.is_empty();
    let parents = target.parents;
    let menu = menu
        .entry(t!("Add Tag…"), None, {
            let actions = actions.clone();
            move |window, cx| actions.add_tag(sha, window, cx)
        })
        .entry(t!("Create Branch…"), None, {
            let actions = actions.clone();
            let short_sha = short_sha.clone();
            move |window, cx| actions.create_branch(sha.to_string(), short_sha.clone(), window, cx)
        })
        .entry(t!("Check Out…"), None, {
            let actions = actions.clone();
            move |window, cx| actions.checkout_commit(sha, window, cx)
        })
        .entry(t!("Cherry-pick…"), None, {
            let actions = actions.clone();
            move |window, cx| actions.cherry_pick(sha, window, cx)
        })
        .entry(t!("Revert…"), None, {
            let actions = actions.clone();
            move |window, cx| actions.revert(sha, parents.clone(), window, cx)
        })
        .item(
            ContextMenuEntry::new(t!("Drop…"))
                .disabled(is_merge || !has_parent)
                .handler({
                    let actions = actions.clone();
                    move |window, cx| actions.drop_commit(sha, window, cx)
                }),
        )
        .separator()
        .entry(t!("Merge into Current Branch…"), None, {
            let actions = actions.clone();
            let short_sha = short_sha.clone();
            move |window, cx| actions.merge(sha.to_string().into(), short_sha.clone(), window, cx)
        })
        .entry(t!("Rebase Current Branch on This Commit…"), None, {
            let actions = actions.clone();
            let short_sha = short_sha.clone();
            move |window, cx| actions.rebase(sha.to_string(), short_sha.clone(), window, cx)
        })
        .entry(t!("Reset Current Branch to This Commit…"), None, {
            let actions = actions.clone();
            move |window, cx| actions.reset(sha, window, cx)
        })
        .separator();
    match target.subject {
        Some(subject) => copy_entry(menu, t!("Copy Subject"), subject.to_string()),
        None => menu,
    }
}

/// Adds the Git Graph's operations on a branch, remote branch or tag to its context menu.
pub(crate) fn add_ref_actions(
    menu: ContextMenu,
    actions: GraphActions,
    graph_ref: GraphRef,
    current_branch: Option<SharedString>,
) -> ContextMenu {
    match graph_ref {
        GraphRef::LocalBranch(branch) => {
            let is_current = current_branch.as_ref() == Some(&branch);
            menu.when(!is_current, |menu| {
                menu.entry(t!("Check Out Branch"), None, {
                    let actions = actions.clone();
                    let branch = branch.clone();
                    move |window, cx| actions.checkout_branch(branch.clone(), window, cx)
                })
            })
            .entry(t!("Rename Branch…"), None, {
                let actions = actions.clone();
                let branch = branch.clone();
                move |window, cx| actions.rename_branch(branch.clone(), window, cx)
            })
            .when(!is_current, |menu| {
                menu.entry(t!("Delete Branch…"), None, {
                    let actions = actions.clone();
                    let branch = branch.clone();
                    move |window, cx| actions.delete_branch(branch.clone(), window, cx)
                })
                .entry(t!("Merge into Current Branch…"), None, {
                    let actions = actions.clone();
                    let branch = branch.clone();
                    move |window, cx| actions.merge(branch.clone(), branch.clone(), window, cx)
                })
                .entry(t!("Rebase Current Branch on This Branch…"), None, {
                    let actions = actions.clone();
                    let branch = branch.clone();
                    move |window, cx| actions.rebase(branch.to_string(), branch.clone(), window, cx)
                })
            })
            .entry(t!("Push Branch…"), None, {
                let actions = actions.clone();
                let branch = branch.clone();
                move |window, cx| actions.push_branch(branch.clone(), window, cx)
            })
            .entry(t!("Create Branch…"), None, {
                let actions = actions.clone();
                let branch = branch.clone();
                move |window, cx| {
                    actions.create_branch(branch.to_string(), branch.clone(), window, cx)
                }
            })
            .separator()
            .entry(t!("Show Only This Branch"), None, {
                let actions = actions.clone();
                let branch = branch.clone();
                move |_, cx| actions.show_only_branch(branch.clone(), cx)
            })
            .map(|menu| copy_entry(menu, t!("Copy Branch Name"), branch.to_string()))
        }
        GraphRef::RemoteBranch {
            full_name,
            remote,
            branch,
        } => menu
            .entry(t!("Check Out Branch…"), None, {
                let actions = actions.clone();
                let full_name = full_name.clone();
                let branch = branch.clone();
                move |window, cx| {
                    actions.checkout_remote_branch(full_name.clone(), branch.clone(), window, cx)
                }
            })
            .entry(t!("Delete Remote Branch…"), None, {
                let actions = actions.clone();
                let full_name = full_name.clone();
                let remote = remote.clone();
                let branch = branch.clone();
                move |window, cx| {
                    actions.delete_remote_branch(
                        full_name.clone(),
                        remote.clone(),
                        branch.clone(),
                        window,
                        cx,
                    )
                }
            })
            .entry(t!("Fetch into Local Branch…"), None, {
                let actions = actions.clone();
                let remote = remote.clone();
                let branch = branch.clone();
                move |window, cx| {
                    actions.fetch_into_local_branch(remote.clone(), branch.clone(), window, cx)
                }
            })
            .entry(t!("Merge into Current Branch…"), None, {
                let actions = actions.clone();
                let full_name = full_name.clone();
                move |window, cx| actions.merge(full_name.clone(), full_name.clone(), window, cx)
            })
            .entry(t!("Pull into Current Branch…"), None, {
                let actions = actions.clone();
                let remote = remote.clone();
                let branch = branch.clone();
                move |window, cx| {
                    actions.pull_into_current_branch(remote.clone(), branch.clone(), window, cx)
                }
            })
            .separator()
            .entry(t!("Show Only This Branch"), None, {
                let actions = actions.clone();
                let full_name = full_name.clone();
                move |_, cx| actions.show_only_branch(full_name.clone(), cx)
            })
            .map(|menu| copy_entry(menu, t!("Copy Branch Name"), full_name.to_string())),
        GraphRef::Tag(tag) => menu
            .entry(t!("Delete Tag…"), None, {
                let actions = actions.clone();
                let tag = tag.clone();
                move |window, cx| actions.delete_tag(tag.clone(), window, cx)
            })
            .entry(t!("Push Tag…"), None, {
                let actions = actions.clone();
                let tag = tag.clone();
                move |window, cx| actions.push_tag(tag.clone(), window, cx)
            })
            .entry(t!("Create Branch…"), None, {
                let actions = actions.clone();
                let tag = tag.clone();
                move |window, cx| actions.create_branch(tag.to_string(), tag.clone(), window, cx)
            })
            .separator()
            .map(|menu| copy_entry(menu, t!("Copy Tag Name"), tag.to_string())),
    }
}

pub(crate) fn stash_context_menu(
    actions: GraphActions,
    index: usize,
    oid: Oid,
    focus_handle: FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    ContextMenu::build(window, cx, move |menu, _, _| {
        let menu = menu
            .context(focus_handle)
            .header(t!("Stash {stash}", stash = stash_name(index)))
            .entry(t!("Apply Stash…"), None, {
                let actions = actions.clone();
                move |window, cx| actions.apply_stash(index, false, window, cx)
            })
            .entry(t!("Create Branch from Stash…"), None, {
                let actions = actions.clone();
                move |window, cx| actions.branch_from_stash(index, window, cx)
            })
            .entry(t!("Pop Stash…"), None, {
                let actions = actions.clone();
                move |window, cx| actions.apply_stash(index, true, window, cx)
            })
            .entry(t!("Drop Stash…"), None, {
                let actions = actions.clone();
                move |window, cx| actions.drop_stash(index, window, cx)
            })
            .separator();
        let menu = copy_entry(menu, t!("Copy Stash Name"), stash_name(index));
        copy_entry(menu, t!("Copy Stash SHA"), oid.to_string())
    })
}

pub(crate) fn uncommitted_changes_context_menu(
    actions: GraphActions,
    focus_handle: FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    ContextMenu::build(window, cx, move |menu, _, _| {
        menu.context(focus_handle)
            .header(t!("Uncommitted Changes"))
            .entry(t!("Stash Uncommitted Changes…"), None, {
                let actions = actions.clone();
                move |window, cx| actions.stash_uncommitted_changes(window, cx)
            })
            .entry(t!("Reset Uncommitted Changes…"), None, {
                let actions = actions.clone();
                move |window, cx| actions.reset_uncommitted_changes(window, cx)
            })
            .entry(t!("Clean Untracked Files…"), None, {
                let actions = actions.clone();
                move |window, cx| actions.clean_untracked_files(window, cx)
            })
            .separator()
            .entry(t!("Open Git Panel"), None, {
                let actions = actions.clone();
                move |window, cx| {
                    actions
                        .workspace
                        .update(cx, |workspace, cx| {
                            workspace.focus_panel::<GitPanel>(window, cx);
                        })
                        .log_err();
                }
            })
    })
}

pub(crate) enum DialogField {
    Text {
        label: SharedString,
        initial: String,
        optional: bool,
    },
    Checkbox {
        label: SharedString,
        checked: bool,
    },
    Choice {
        label: SharedString,
        options: Vec<SharedString>,
        selected: usize,
    },
}

impl DialogField {
    fn text(label: SharedString, initial: String) -> Self {
        Self::Text {
            label,
            initial,
            optional: false,
        }
    }

    fn optional_text(label: SharedString, initial: String) -> Self {
        Self::Text {
            label,
            initial,
            optional: true,
        }
    }

    fn checkbox(label: SharedString, checked: bool) -> Self {
        Self::Checkbox { label, checked }
    }

    fn choice(label: SharedString, options: Vec<SharedString>, selected: usize) -> Self {
        Self::Choice {
            label,
            options,
            selected,
        }
    }
}

enum DialogValue {
    Text(String),
    Checked(bool),
    Choice(usize),
}

/// What was entered in a dialog, by the position of each field.
pub(crate) struct DialogValues(Vec<DialogValue>);

impl DialogValues {
    fn text(&self, index: usize) -> String {
        match self.0.get(index) {
            Some(DialogValue::Text(text)) => text.clone(),
            _ => String::new(),
        }
    }

    fn checked(&self, index: usize) -> bool {
        matches!(self.0.get(index), Some(DialogValue::Checked(true)))
    }

    fn choice(&self, index: usize) -> usize {
        match self.0.get(index) {
            Some(DialogValue::Choice(choice)) => *choice,
            _ => 0,
        }
    }
}

pub(crate) struct DialogSpec {
    title: SharedString,
    message: Option<SharedString>,
    fields: Vec<DialogField>,
    confirm_label: SharedString,
    destructive: bool,
}

enum DialogFieldState {
    Text {
        label: SharedString,
        editor: Entity<Editor>,
        optional: bool,
    },
    Checkbox {
        label: SharedString,
        checked: bool,
    },
    Choice {
        label: SharedString,
        options: Vec<SharedString>,
        selected: usize,
    },
}

type DialogConfirm = Box<dyn FnOnce(DialogValues, &mut Window, &mut App)>;

/// Asks for the details of a git operation, such as a new branch's name, before running it.
struct GitActionDialog {
    title: SharedString,
    message: Option<SharedString>,
    fields: Vec<DialogFieldState>,
    confirm_label: SharedString,
    destructive: bool,
    error: Option<SharedString>,
    focus_handle: FocusHandle,
    on_confirm: Option<DialogConfirm>,
}

impl GitActionDialog {
    fn new(
        spec: DialogSpec,
        on_confirm: DialogConfirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut fields = Vec::with_capacity(spec.fields.len());
        for field in spec.fields {
            fields.push(match field {
                DialogField::Text {
                    label,
                    initial,
                    optional,
                } => {
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        editor.set_text(initial, window, cx);
                        editor
                    });
                    DialogFieldState::Text {
                        label,
                        editor,
                        optional,
                    }
                }
                DialogField::Checkbox { label, checked } => {
                    DialogFieldState::Checkbox { label, checked }
                }
                DialogField::Choice {
                    label,
                    options,
                    selected,
                } => DialogFieldState::Choice {
                    label,
                    options,
                    selected,
                },
            });
        }
        Self {
            title: spec.title,
            message: spec.message,
            fields,
            confirm_label: spec.confirm_label,
            destructive: spec.destructive,
            error: None,
            focus_handle: cx.focus_handle(),
            on_confirm: Some(on_confirm),
        }
    }

    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let mut values = Vec::with_capacity(self.fields.len());
        for field in &self.fields {
            match field {
                DialogFieldState::Text {
                    label,
                    editor,
                    optional,
                } => {
                    let text = editor.read(cx).text(cx).trim().to_string();
                    if text.is_empty() && !optional {
                        self.error = Some(t!("{field} can't be empty.", field = label));
                        cx.notify();
                        return;
                    }
                    values.push(DialogValue::Text(text));
                }
                DialogFieldState::Checkbox { checked, .. } => {
                    values.push(DialogValue::Checked(*checked))
                }
                DialogFieldState::Choice { selected, .. } => {
                    values.push(DialogValue::Choice(*selected))
                }
            }
        }
        let Some(on_confirm) = self.on_confirm.take() else {
            return;
        };
        cx.emit(DismissEvent);
        // Runs once this dialog is closed, so a dialog or password prompt it opens isn't closed with it.
        window.defer(cx, move |window, cx| {
            on_confirm(DialogValues(values), window, cx)
        });
    }

    fn render_field(
        &self,
        index: usize,
        field: &DialogFieldState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match field {
            DialogFieldState::Text { label, editor, .. } => {
                labeled_editor(label.clone(), editor, cx).into_any_element()
            }
            DialogFieldState::Checkbox { label, checked } => Checkbox::new(
                ("git-action-dialog-checkbox", index),
                ToggleState::from(*checked),
            )
            .label(label.clone())
            .on_click(cx.listener(move |this, state: &ToggleState, _, cx| {
                if let Some(DialogFieldState::Checkbox { checked, .. }) = this.fields.get_mut(index)
                {
                    *checked = state.selected();
                }
                cx.notify();
            }))
            .into_any_element(),
            DialogFieldState::Choice {
                label,
                options,
                selected,
            } => v_flex()
                .gap_1()
                .child(
                    Label::new(label.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .children(options.iter().enumerate().map(|(option_index, option)| {
                    Checkbox::new(
                        SharedString::from(format!(
                            "git-action-dialog-choice-{index}-{option_index}"
                        )),
                        ToggleState::from(option_index == *selected),
                    )
                    .label(option.clone())
                    .on_click(cx.listener(
                        move |this, _: &ToggleState, _, cx| {
                            if let Some(DialogFieldState::Choice { selected, .. }) =
                                this.fields.get_mut(index)
                            {
                                *selected = option_index;
                            }
                            cx.notify();
                        },
                    ))
                }))
                .into_any_element(),
        }
    }
}

impl EventEmitter<DismissEvent> for GitActionDialog {}
impl ModalView for GitActionDialog {}

impl Focusable for GitActionDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.fields
            .iter()
            .find_map(|field| match field {
                DialogFieldState::Text { editor, .. } => Some(editor.focus_handle(cx)),
                _ => None,
            })
            .unwrap_or_else(|| self.focus_handle.clone())
    }
}

impl Render for GitActionDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fields = self
            .fields
            .iter()
            .enumerate()
            .map(|(index, field)| self.render_field(index, field, cx))
            .collect::<Vec<_>>();
        let confirm_style = if self.destructive {
            ButtonStyle::Tinted(TintColor::Error)
        } else {
            ButtonStyle::Filled
        };
        v_flex()
            .key_context("GitActionDialog")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_2(cx)
            .w(rems(32.))
            .child(
                h_flex()
                    .px_3()
                    .pt_3()
                    .pb_1()
                    .gap_1p5()
                    .child(Icon::new(IconName::GitBranch).size(IconSize::Small))
                    .child(Headline::new(self.title.clone()).size(HeadlineSize::XSmall)),
            )
            .when_some(self.message.clone(), |this, message| {
                this.child(
                    div()
                        .px_3()
                        .pb_1()
                        .child(Label::new(message).color(Color::Muted)),
                )
            })
            .child(v_flex().px_3().py_2().gap_2().children(fields))
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .px_3()
                        .pb_1()
                        .child(Label::new(error).size(LabelSize::Small).color(Color::Error)),
                )
            })
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .justify_end()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Button::new("git-action-dialog-cancel", t!("Cancel")).on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.cancel(&Cancel, window, cx)
                            }),
                        ),
                    )
                    .child(
                        Button::new("git-action-dialog-confirm", self.confirm_label.clone())
                            .style(confirm_style)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.confirm(&Confirm, window, cx)
                            })),
                    ),
            )
    }
}

#[derive(Clone, Debug, PartialEq)]
struct RemoteConfig {
    name: String,
    fetch_url: String,
    /// Set only when pushing goes to a different URL than fetching.
    push_url: Option<String>,
}

fn parse_remotes(output: &str) -> Vec<RemoteConfig> {
    let mut remotes: Vec<RemoteConfig> = Vec::new();
    for line in output.lines() {
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        let (url, is_push) = if let Some(url) = rest.strip_suffix(" (fetch)") {
            (url, false)
        } else if let Some(url) = rest.strip_suffix(" (push)") {
            (url, true)
        } else {
            continue;
        };
        let index = match remotes.iter().position(|remote| remote.name == name) {
            Some(index) => index,
            None => {
                remotes.push(RemoteConfig {
                    name: name.to_string(),
                    fetch_url: String::new(),
                    push_url: None,
                });
                remotes.len() - 1
            }
        };
        let Some(remote) = remotes.get_mut(index) else {
            continue;
        };
        if is_push {
            remote.push_url = Some(url.to_string());
        } else {
            remote.fetch_url = url.to_string();
        }
    }
    for remote in &mut remotes {
        if remote.push_url.as_deref() == Some(remote.fetch_url.as_str()) {
            remote.push_url = None;
        }
    }
    remotes
}

#[derive(Clone, Default)]
struct ScopedValue {
    local: Option<String>,
    global: Option<String>,
}

impl ScopedValue {
    /// The value git uses, and whether it comes from this repository's own config.
    fn effective(&self) -> Option<(&str, bool)> {
        self.local
            .as_deref()
            .map(|value| (value, true))
            .or_else(|| self.global.as_deref().map(|value| (value, false)))
    }
}

enum SettingsForm {
    Remote {
        original: Option<RemoteConfig>,
        name: Entity<Editor>,
        fetch_url: Entity<Editor>,
        push_url: Entity<Editor>,
        fetch_after_adding: bool,
    },
    User {
        name: Entity<Editor>,
        email: Entity<Editor>,
        global: bool,
    },
}

/// Shows and edits a repository's remotes and the user name and email its commits are made with.
pub(crate) struct RepositorySettingsModal {
    actions: GraphActions,
    repository_name: SharedString,
    repository_path: SharedString,
    remotes: Option<Vec<RemoteConfig>>,
    user_name: ScopedValue,
    user_email: ScopedValue,
    load_error: Option<SharedString>,
    form: Option<SettingsForm>,
    form_error: Option<SharedString>,
    saving: bool,
    focus_handle: FocusHandle,
    _load_task: Option<Task<()>>,
    _save_task: Option<Task<()>>,
}

pub(crate) fn open_repository_settings(actions: GraphActions, window: &mut Window, cx: &mut App) {
    let workspace = actions.workspace.clone();
    workspace
        .update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                RepositorySettingsModal::new(actions, window, cx)
            });
        })
        .log_err();
}

fn single_line_editor(text: &str, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_text(text.to_string(), window, cx);
        editor
    })
}

fn labeled_editor(label: SharedString, editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
        .child(
            div()
                .px_2()
                .py_1()
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().editor_background)
                .child(editor.clone()),
        )
}

impl RepositorySettingsModal {
    fn new(actions: GraphActions, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (repository_name, repository_path) = actions
            .repository
            .upgrade()
            .map(|repository| {
                let repository = repository.read(cx);
                (
                    repository.display_name(),
                    SharedString::from(
                        repository
                            .work_directory_abs_path
                            .to_string_lossy()
                            .into_owned(),
                    ),
                )
            })
            .unwrap_or_default();
        let mut this = Self {
            actions,
            repository_name,
            repository_path,
            remotes: None,
            user_name: ScopedValue::default(),
            user_email: ScopedValue::default(),
            load_error: None,
            form: None,
            form_error: None,
            saving: false,
            focus_handle: cx.focus_handle(),
            _load_task: None,
            _save_task: None,
        };
        this.load(cx);
        this
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let runner = match self.actions.runner.clone() {
            Ok(runner) => runner,
            Err(message) => {
                self.load_error = Some(message);
                return;
            }
        };
        let remotes = runner.run_checked(git_args(["remote", "-v"]), cx);
        // A missing value makes `git config --get` fail, which only means it isn't set.
        let config = [
            ("--local", "user.name"),
            ("--local", "user.email"),
            ("--global", "user.name"),
            ("--global", "user.email"),
        ]
        .map(|(scope, key)| runner.run(git_args(["config", scope, "--get", key]), cx));
        self._load_task = Some(cx.spawn(async move |this, cx| {
            let remotes = remotes.await.map(|output| parse_remotes(&output));
            let mut values = Vec::with_capacity(config.len());
            for task in config {
                values.push(
                    task.await
                        .ok()
                        .filter(|output| output.success)
                        .map(|output| output.stdout.trim().to_string())
                        .filter(|value| !value.is_empty()),
                );
            }
            let value = |index: usize| values.get(index).cloned().flatten();
            this.update(cx, |this, cx| {
                match remotes {
                    Ok(remotes) => {
                        this.remotes = Some(remotes);
                        this.load_error = None;
                    }
                    Err(error) => this.load_error = Some(format!("{error:#}").into()),
                }
                this.user_name = ScopedValue {
                    local: value(0),
                    global: value(2),
                };
                this.user_email = ScopedValue {
                    local: value(1),
                    global: value(3),
                };
                cx.notify();
            })
            .log_err();
        }));
    }

    fn edit_remote(
        &mut self,
        remote: Option<RemoteConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = single_line_editor(
            remote.as_ref().map_or("", |remote| remote.name.as_str()),
            window,
            cx,
        );
        let fetch_url = single_line_editor(
            remote
                .as_ref()
                .map_or("", |remote| remote.fetch_url.as_str()),
            window,
            cx,
        );
        let push_url = single_line_editor(
            remote
                .as_ref()
                .and_then(|remote| remote.push_url.as_deref())
                .unwrap_or(""),
            window,
            cx,
        );
        window.focus(&name.focus_handle(cx), cx);
        self.form = Some(SettingsForm::Remote {
            original: remote,
            name,
            fetch_url,
            push_url,
            fetch_after_adding: true,
        });
        self.form_error = None;
        cx.notify();
    }

    fn edit_user(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (name, name_is_local) = self
            .user_name
            .effective()
            .map(|(value, is_local)| (value.to_string(), is_local))
            .unwrap_or_default();
        let email = self
            .user_email
            .effective()
            .map(|(value, _)| value.to_string())
            .unwrap_or_default();
        let global = !name_is_local && self.user_name.global.is_some();
        let name = single_line_editor(&name, window, cx);
        let email = single_line_editor(&email, window, cx);
        window.focus(&name.focus_handle(cx), cx);
        self.form = Some(SettingsForm::User {
            name,
            email,
            global,
        });
        self.form_error = None;
        cx.notify();
    }

    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.form.take().is_some() {
            self.form_error = None;
            cx.notify();
        } else {
            cx.emit(DismissEvent);
        }
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.save_form(window, cx);
    }

    /// The git commands that save the form, the remote to fetch afterwards, and the settings they remove.
    fn form_commands(
        &self,
        cx: &App,
    ) -> Result<(Vec<(Vec<String>, bool)>, Option<SharedString>, Vec<String>), SharedString> {
        let Some(form) = &self.form else {
            return Ok((Vec::new(), None, Vec::new()));
        };
        let mut removed = Vec::new();
        let text = |editor: &Entity<Editor>| editor.read(cx).text(cx).trim().to_string();
        let mut commands: Vec<(Vec<String>, bool)> = Vec::new();
        let mut fetch_remote = None;
        match form {
            SettingsForm::Remote {
                original,
                name,
                fetch_url,
                push_url,
                fetch_after_adding,
            } => {
                let name = text(name);
                let fetch_url = text(fetch_url);
                let push_url = text(push_url);
                if name.is_empty() || fetch_url.is_empty() {
                    return Err(t!("Enter the remote's name and fetch URL."));
                }
                match original {
                    None => {
                        commands.push((
                            vec!["remote".into(), "add".into(), name.clone(), fetch_url],
                            false,
                        ));
                        if !push_url.is_empty() {
                            commands.push((
                                vec![
                                    "remote".into(),
                                    "set-url".into(),
                                    "--push".into(),
                                    name.clone(),
                                    push_url,
                                ],
                                false,
                            ));
                        }
                        if *fetch_after_adding {
                            fetch_remote = Some(SharedString::from(name));
                        }
                    }
                    Some(original) => {
                        if original.name != name {
                            commands.push((
                                vec![
                                    "remote".into(),
                                    "rename".into(),
                                    original.name.clone(),
                                    name.clone(),
                                ],
                                false,
                            ));
                        }
                        if original.fetch_url != fetch_url {
                            commands.push((
                                vec!["remote".into(), "set-url".into(), name.clone(), fetch_url],
                                false,
                            ));
                        }
                        if original.push_url.clone().unwrap_or_default() != push_url {
                            if push_url.is_empty() {
                                removed.push(format!("remote.{name}.pushurl"));
                                // Unsetting a value that isn't set fails, which is fine.
                                commands.push((
                                    vec![
                                        "config".into(),
                                        "--unset".into(),
                                        format!("remote.{name}.pushurl"),
                                    ],
                                    true,
                                ));
                            } else {
                                commands.push((
                                    vec![
                                        "remote".into(),
                                        "set-url".into(),
                                        "--push".into(),
                                        name,
                                        push_url,
                                    ],
                                    false,
                                ));
                            }
                        }
                    }
                }
            }
            SettingsForm::User {
                name,
                email,
                global,
            } => {
                let scope = if *global { "--global" } else { "--local" };
                let current = [
                    ("user.name", &self.user_name),
                    ("user.email", &self.user_email),
                ];
                for (key, value) in [("user.name", text(name)), ("user.email", text(email))] {
                    if value.is_empty() {
                        let is_set = current.iter().any(|(current_key, current_value)| {
                            *current_key == key
                                && if *global {
                                    current_value.global.is_some()
                                } else {
                                    current_value.local.is_some()
                                }
                        });
                        if is_set {
                            removed.push(key.to_string());
                        }
                        commands.push((git_args(["config", scope, "--unset", key]), true));
                    } else {
                        commands.push((
                            vec!["config".into(), scope.into(), key.into(), value],
                            false,
                        ));
                    }
                }
            }
        }
        Ok((commands, fetch_remote, removed))
    }

    fn save_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving || self.form.is_none() {
            return;
        }
        let runner = match self.actions.runner.clone() {
            Ok(runner) => runner,
            Err(message) => {
                self.form_error = Some(message);
                cx.notify();
                return;
            }
        };
        let (commands, fetch_remote, removed) = match self.form_commands(cx) {
            Ok(commands) => commands,
            Err(message) => {
                self.form_error = Some(message);
                cx.notify();
                return;
            }
        };
        if removed.is_empty() {
            self.run_save(runner, commands, fetch_remote, window, cx);
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &t!("Remove {settings}?", settings = removed.join(", ")),
            Some(t!("Empty fields remove these settings from the git config.").as_str()),
            &[
                PromptButton::new(t!("Remove")),
                PromptButton::cancel(t!("Cancel")),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await.ok() == Some(0) {
                this.update_in(cx, |this, window, cx| {
                    this.run_save(runner, commands, fetch_remote, window, cx)
                })
                .log_err();
            }
        })
        .detach();
    }

    fn run_save(
        &mut self,
        runner: GitRunner,
        commands: Vec<(Vec<String>, bool)>,
        fetch_remote: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let task = runner.run_sequence(commands, cx);
        self.saving = true;
        self.form_error = None;
        cx.notify();
        self._save_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match result {
                    Ok(()) => {
                        this.form = None;
                        this.load(cx);
                        this.actions.reload_graph(cx);
                        if let Some(remote) = fetch_remote {
                            this.actions.fetch_remote(remote, window, cx);
                        }
                    }
                    Err(error) => this.form_error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn delete_remote(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &t!("Delete the remote {remote}?", remote = name),
            Some(
                t!(
                    "Its remote branches disappear from this repository. Nothing changes on the remote itself."
                )
                .as_str(),
            ),
            &[
                PromptButton::new(t!("Delete")),
                PromptButton::cancel(t!("Cancel")),
            ],
            cx,
        );
        let runner = self.actions.runner.clone();
        self._save_task = Some(cx.spawn_in(window, async move |this, cx| {
            if answer.await.ok() != Some(0) {
                return;
            }
            let result = match runner {
                Ok(runner) => {
                    match cx.update(|_, cx| {
                        runner.run_checked(vec!["remote".into(), "remove".into(), name], cx)
                    }) {
                        Ok(task) => task.await.map(|_| ()),
                        Err(error) => Err(error),
                    }
                }
                Err(message) => Err(anyhow!("{message}")),
            };
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.load(cx);
                        this.actions.reload_graph(cx);
                    }
                    Err(error) => this.load_error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn prune_remote(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let actions = self.actions.clone();
        self.actions.confirm(
            t!("Prune {remote}?", remote = name),
            Some(t!(
                "The remote branches that were deleted on {remote} are removed from this repository.",
                remote = name
            )),
            t!("Prune"),
            move |window, cx| {
                actions.run_git(
                    "remote prune",
                    vec!["remote".into(), "prune".into(), name.clone()],
                    Some(t!("Pruned the deleted branches of {remote}", remote = name)),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn update_view_options(
        &mut self,
        update: impl FnOnce(&mut GraphViewOptions),
        cx: &mut Context<Self>,
    ) {
        self.actions
            .graph
            .update(cx, |graph, cx| {
                let mut options = graph.view_options();
                update(&mut options);
                graph.set_view_options(options, cx);
            })
            .log_err();
        cx.notify();
    }

    fn render_view_options(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let options = self
            .actions
            .graph
            .upgrade()
            .map(|graph| graph.read(cx).view_options())
            .unwrap_or_default();
        let mut option = |id: &'static str,
                          label: SharedString,
                          description: Option<SharedString>,
                          checked: bool,
                          update: fn(&mut GraphViewOptions, bool)| {
            v_flex()
                .child(
                    Checkbox::new(id, ToggleState::from(checked))
                        .label(label)
                        .on_click(cx.listener(move |this, state: &ToggleState, _, cx| {
                            let checked = state.selected();
                            this.update_view_options(|options| update(options, checked), cx);
                        })),
                )
                .when_some(description, |this, description| {
                    this.child(
                        div().pl_6().child(
                            Label::new(description)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                    )
                })
        };
        let body = v_flex()
            .gap_1()
            .child(option(
                "git-settings-show-stashes",
                t!("Show Stashes"),
                None,
                options.show_stashes,
                |options, checked| options.show_stashes = checked,
            ))
            .child(option(
                "git-settings-show-tags",
                t!("Show Tags"),
                None,
                options.show_tags,
                |options, checked| options.show_tags = checked,
            ))
            .child(option(
                "git-settings-show-remote-branches",
                t!("Show Remote Branches"),
                None,
                !options.hide_remote_branches,
                |options, checked| options.hide_remote_branches = !checked,
            ))
            .child(option(
                "git-settings-include-reflog-commits",
                t!("Include commits only mentioned by reflogs"),
                Some(t!(
                    "Such as commits left behind by a reset or a rebase. Only applies when showing all branches."
                )),
                options.include_reflog_commits,
                |options, checked| options.include_reflog_commits = checked,
            ))
            .child(option(
                "git-settings-first-parent-only",
                t!("Only follow the first parent of commits"),
                Some(t!(
                    "Hides the commits that only join the history through a merge."
                )),
                options.first_parent_only,
                |options, checked| options.first_parent_only = checked,
            ));
        render_settings_section(t!("General"), div(), body, cx)
    }

    fn render_user_details(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let row = |label: SharedString, value: &ScopedValue| {
            let (text, scope) = match value.effective() {
                Some((text, true)) => (
                    SharedString::from(text.to_string()),
                    Some(t!("this repository")),
                ),
                Some((text, false)) => (
                    SharedString::from(text.to_string()),
                    Some(t!("all repositories")),
                ),
                None => (t!("Not set"), None),
            };
            h_flex()
                .gap_2()
                .child(
                    div()
                        .w(rems(4.))
                        .child(Label::new(label).size(LabelSize::Small).color(Color::Muted)),
                )
                .child(Label::new(text).size(LabelSize::Small))
                .when_some(scope, |this, scope| {
                    this.child(
                        Label::new(scope)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                })
        };
        render_settings_section(
            t!("User Details"),
            IconButton::new("git-settings-edit-user", IconName::Pencil)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(t!("Edit User Details")))
                .on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.edit_user(window, cx)),
                ),
            v_flex()
                .gap_1()
                .child(row(t!("Name"), &self.user_name))
                .child(row(t!("Email"), &self.user_email)),
            cx,
        )
    }

    fn render_remote(
        &self,
        index: usize,
        remote: &RemoteConfig,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = remote.name.clone();
        let button = |id: &'static str, icon: IconName, tooltip: SharedString| {
            IconButton::new((id, index), icon)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(tooltip))
        };
        v_flex()
            .gap_0p5()
            .child(
                h_flex()
                    .justify_between()
                    .child(Label::new(remote.name.clone()))
                    .child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                button("git-settings-fetch", IconName::CloudDownload, t!("Fetch"))
                                    .on_click({
                                        let name = name.clone();
                                        cx.listener(move |this, _: &ClickEvent, window, cx| {
                                            this.actions.fetch_remote(
                                                name.clone().into(),
                                                window,
                                                cx,
                                            )
                                        })
                                    }),
                            )
                            .child(
                                button(
                                    "git-settings-prune",
                                    IconName::Eraser,
                                    t!("Prune: remove the branches deleted on the remote"),
                                )
                                .on_click({
                                    let name = name.clone();
                                    cx.listener(move |this, _: &ClickEvent, window, cx| {
                                        this.prune_remote(name.clone(), window, cx)
                                    })
                                }),
                            )
                            .child(
                                button(
                                    "git-settings-edit-remote",
                                    IconName::Pencil,
                                    t!("Edit Remote"),
                                )
                                .on_click({
                                    let remote = remote.clone();
                                    cx.listener(move |this, _: &ClickEvent, window, cx| {
                                        this.edit_remote(Some(remote.clone()), window, cx)
                                    })
                                }),
                            )
                            .child(
                                button(
                                    "git-settings-delete-remote",
                                    IconName::Trash,
                                    t!("Delete Remote"),
                                )
                                .on_click({
                                    let name = name.clone();
                                    cx.listener(move |this, _: &ClickEvent, window, cx| {
                                        this.delete_remote(name.clone(), window, cx)
                                    })
                                }),
                            ),
                    ),
            )
            .child(
                Label::new(t!("Fetch: {url}", url = remote.fetch_url))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
            .child(
                Label::new(t!(
                    "Push: {url}",
                    url = remote.push_url.as_deref().unwrap_or(&remote.fetch_url)
                ))
                .size(LabelSize::Small)
                .color(Color::Muted)
                .truncate(),
            )
            .into_any_element()
    }

    fn render_remotes(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.remotes {
            None => Label::new(t!("Loading…"))
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
            Some(remotes) if remotes.is_empty() => {
                Label::new(t!("This repository has no remotes."))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .into_any_element()
            }
            Some(remotes) => v_flex()
                .gap_2()
                .children(
                    remotes
                        .iter()
                        .enumerate()
                        .map(|(index, remote)| self.render_remote(index, remote, cx)),
                )
                .into_any_element(),
        };
        render_settings_section(
            t!("Remotes"),
            Button::new("git-settings-add-remote", t!("Add Remote"))
                .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                .label_size(LabelSize::Small)
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.edit_remote(None, window, cx)
                })),
            body,
            cx,
        )
    }

    fn render_form(&self, form: &SettingsForm, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, body) = match form {
            SettingsForm::Remote {
                original,
                name,
                fetch_url,
                push_url,
                fetch_after_adding,
            } => (
                match original {
                    Some(original) => t!("Edit Remote {remote}", remote = original.name),
                    None => t!("Add Remote"),
                },
                v_flex()
                    .gap_2()
                    .child(labeled_editor(t!("Name"), name, cx))
                    .child(labeled_editor(t!("Fetch URL"), fetch_url, cx))
                    .child(labeled_editor(
                        t!("Push URL (leave empty to push to the fetch URL)"),
                        push_url,
                        cx,
                    ))
                    .when(original.is_none(), |this| {
                        this.child(
                            Checkbox::new(
                                "git-settings-fetch-after-adding",
                                ToggleState::from(*fetch_after_adding),
                            )
                            .label(t!("Fetch from it right away"))
                            .on_click(cx.listener(
                                |this, state: &ToggleState, _, cx| {
                                    if let Some(SettingsForm::Remote {
                                        fetch_after_adding, ..
                                    }) = &mut this.form
                                    {
                                        *fetch_after_adding = state.selected();
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .into_any_element(),
            ),
            SettingsForm::User {
                name,
                email,
                global,
            } => (
                t!("Edit User Details"),
                v_flex()
                    .gap_2()
                    .child(labeled_editor(t!("Name"), name, cx))
                    .child(labeled_editor(t!("Email"), email, cx))
                    .child(
                        Checkbox::new("git-settings-user-global", ToggleState::from(*global))
                            .label(t!("Use for all repositories (global config)"))
                            .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                                if let Some(SettingsForm::User { global, .. }) = &mut this.form {
                                    *global = state.selected();
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Label::new(t!("Leave a field empty to remove it."))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .into_any_element(),
            ),
        };
        v_flex()
            .px_3()
            .py_2()
            .gap_2()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().surface_background)
            .child(Label::new(title))
            .child(body)
            .when_some(self.form_error.clone(), |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .child(
                h_flex()
                    .gap_1()
                    .justify_end()
                    .child(
                        Button::new("git-settings-form-cancel", t!("Cancel")).on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.cancel(&Cancel, window, cx)
                            }),
                        ),
                    )
                    .child(
                        Button::new("git-settings-form-save", t!("Save"))
                            .style(ButtonStyle::Filled)
                            .disabled(self.saving)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.save_form(window, cx)
                            })),
                    ),
            )
    }
}

fn render_settings_section(
    title: SharedString,
    end_slot: impl IntoElement,
    body: impl IntoElement,
    cx: &App,
) -> impl IntoElement {
    v_flex()
        .px_3()
        .py_2()
        .gap_1p5()
        .border_t_1()
        .border_color(cx.theme().colors().border_variant)
        .child(
            h_flex()
                .justify_between()
                .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
                .child(end_slot),
        )
        .child(body)
}

impl EventEmitter<DismissEvent> for RepositorySettingsModal {}
impl ModalView for RepositorySettingsModal {}

impl Focusable for RepositorySettingsModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.form {
            Some(SettingsForm::Remote { name, .. }) | Some(SettingsForm::User { name, .. }) => {
                name.focus_handle(cx)
            }
            None => self.focus_handle.clone(),
        }
    }
}

impl Render for RepositorySettingsModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let form = self
            .form
            .as_ref()
            .map(|form| self.render_form(form, cx).into_any_element());
        v_flex()
            .key_context("GitRepositorySettings")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_2(cx)
            .w(rems(40.))
            .child(
                v_flex()
                    .px_3()
                    .pt_3()
                    .pb_2()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(Icon::new(IconName::Settings).size(IconSize::Small))
                            .child(
                                Headline::new(t!(
                                    "Repository Settings: {repository}",
                                    repository = self.repository_name
                                ))
                                .size(HeadlineSize::XSmall),
                            ),
                    )
                    .child(
                        Label::new(self.repository_path.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
            .child(
                v_flex()
                    .id("git-repository-settings-content")
                    .max_h(window.viewport_size().height * 0.7)
                    .overflow_y_scroll()
                    .child(self.render_view_options(cx))
                    .child(self.render_user_details(cx))
                    .child(self.render_remotes(cx))
                    .when_some(self.load_error.clone(), |this, error| {
                        this.child(
                            div().px_3().py_2().child(
                                Label::new(error).size(LabelSize::Small).color(Color::Error),
                            ),
                        )
                    })
                    .children(form),
            )
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .justify_end()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Button::new("git-settings-close", t!("Close")).on_click(
                            cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(DismissEvent)),
                        ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_remotes_with_separate_push_urls() {
        let output = "origin\thttps://example.com/a.git (fetch)\n\
            origin\thttps://example.com/a.git (push)\n\
            fork\tgit@example.com:me/a.git (fetch)\n\
            fork\tgit@example.com:me/b.git (push)\n";
        assert_eq!(
            parse_remotes(output),
            vec![
                RemoteConfig {
                    name: "origin".into(),
                    fetch_url: "https://example.com/a.git".into(),
                    push_url: None,
                },
                RemoteConfig {
                    name: "fork".into(),
                    fetch_url: "git@example.com:me/a.git".into(),
                    push_url: Some("git@example.com:me/b.git".into()),
                },
            ]
        );
    }

    #[test]
    fn parses_reflog_commits_with_their_parents() {
        let child = "0123456789abcdef0123456789abcdef01234567";
        let parent = "89abcdef0123456789abcdef0123456789abcdef";
        let commits = parse_commit_parents(&format!("{child} {parent}\n{parent}\nnot a commit\n"));
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].parents.len(), 1);
        assert!(commits[1].parents.is_empty());
    }

    #[test]
    fn parses_commit_authors() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let authors = parse_commit_authors(&format!("{sha}\tAda Lovelace\nnot a commit\n"));
        assert_eq!(authors.len(), 1);
        assert_eq!(authors[0].1.as_ref(), "Ada Lovelace");
    }

    #[test]
    fn remote_decorations_need_a_known_remote() {
        let remotes = HashSet::from_iter(["origin".to_string()]);
        assert!(is_remote_decoration("origin/main", &remotes));
        assert!(is_remote_decoration("origin/HEAD", &remotes));
        assert!(!is_remote_decoration("feature/login", &remotes));
        assert!(!is_remote_decoration("HEAD -> main", &remotes));
        assert!(!is_remote_decoration("tag: v1.0", &remotes));
    }
}
