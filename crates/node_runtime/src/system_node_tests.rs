//! Real-process checks for standalone system Node discovery.
//!
//! These intentionally non-deterministic tests run fake executables using the
//! real command implementation, not GPUI's deterministic scheduler or an installed
//! Node. Pure lookup and version parsing are covered by the crate's unit tests.

#![cfg(unix)]

use crate as node_runtime;
use anyhow::Result;
use managed_resources::{
    AuthorizeResourceCommand, ManagedResource, ManagedResourceCommand, ResourceAccessError,
    ResourceAcquisition, ResourceCommand,
};
use node_runtime::{
    InstallNpmPackages, NodeBinaryOptions, NodeDiscoveryError, Npm, NpmContext, PackageManager,
    SystemNode,
};
use semver::Version;
use std::{
    env, fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

fn npm_context(node_path: Option<PathBuf>, npm_path: PathBuf) -> NpmContext {
    NpmContext {
        http: Arc::new(http_client::BlockedHttpClient),
        options: NodeBinaryOptions::default(),
        node_path,
        npm_path: Some(npm_path),
        preference: PackageManager::Npm,
    }
}

async fn acquire_system_npm(context: &NpmContext) -> Result<Npm> {
    let authorization: AuthorizeResourceCommand =
        Rc::new(|_| panic!("System Node must not request installation approval"));
    match Npm::obtain(&"node".into(), context, authorization).await? {
        ResourceAcquisition::Ready {
            resource,
            action: None,
        } => Ok(resource),
        _ => anyhow::bail!("System Node must not require a management action"),
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "This standalone subprocess test needs wall-clock timers, not GPUI's deterministic dispatcher"
)]
fn cancelling_npm_stops_its_process() -> Result<()> {
    use futures::{
        FutureExt as _,
        future::{Either, select},
    };
    use std::time::{Duration, Instant};

    if env::var_os(CHILD).is_some() {
        let directory = env::current_dir()?;
        paths::set_custom_data_dir(&directory.join("data").to_string_lossy());
        return smol::block_on(async {
            let context = npm_context(Some(directory.join("node")), directory.join("npm"));
            let npm = acquire_system_npm(&context).await?;
            let npm_path = npm.system_npm_path();
            let running = npm
                .runtime
                .run_system_npm(&npm_path, Some(&directory), "install", &[])
                .boxed();
            let started = async {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if let Ok(pid) = smol::fs::read_to_string(directory.join("npm.pid")).await
                        && !pid.trim().is_empty()
                    {
                        return Ok(pid.trim().to_owned());
                    }
                    anyhow::ensure!(Instant::now() < deadline, "npm did not start");
                    smol::Timer::after(Duration::from_millis(10)).await;
                }
            }
            .boxed();
            let (pid, running) = match select(running, started).await {
                Either::Left((result, _)) => {
                    anyhow::bail!("npm ended before cancellation: {result:?}")
                }
                Either::Right((pid, running)) => (pid?, running),
            };
            drop(running);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let alive = smol::process::Command::new("/bin/kill")
                    .args(["-0", &pid])
                    .output()
                    .await?
                    .status
                    .success();
                if !alive {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    let killed = smol::process::Command::new("/bin/kill")
                        .args(["-KILL", &pid])
                        .output()
                        .await?;
                    anyhow::ensure!(killed.status.success(), "could not clean up npm fixture");
                    anyhow::bail!("cancelled npm process was still running");
                }
                smol::Timer::after(Duration::from_millis(10)).await;
            }
        });
    }
    let directory = tempfile::tempdir()?;
    fake_node(directory.path(), "echo v22.0.0")?;
    let npm = directory.path().join("npm");
    fs::write(
        &npm,
        "#!/bin/sh\necho $$ > \"$0.pid\"\nexec /bin/sleep 30\n",
    )?;
    fs::set_permissions(&npm, fs::Permissions::from_mode(0o755))?;
    run_child_test(
        "cancelling_npm_stops_its_process",
        directory.path(),
        directory.path(),
    )
}

#[test]
fn configured_runtime_keeps_node_available_when_npm_is_missing() -> Result<()> {
    if env::var_os(CHILD).is_some() {
        let directory = env::current_dir()?;
        paths::set_custom_data_dir(&directory.join("data").to_string_lossy());
        let node = directory.join("node");
        let npm = directory.join("npm");
        return smol::block_on(async {
            for configured_npm in [PathBuf::from("npm"), PathBuf::from("./npm"), npm.clone()] {
                let context = npm_context(Some(node.clone()), configured_npm);
                let npm_resource = acquire_system_npm(&context).await?;
                let npm_path = npm_resource.system_npm_path();
                let runtime = &npm_resource.runtime;
                assert_eq!(runtime.binary_path().await?, node);
                assert!(
                    runtime
                        .run_system_npm(&npm_path, None, "info", &[])
                        .await
                        .is_err()
                );
                assert_eq!(runtime.binary_path().await?, node);

                fs::write(&npm, "#!/bin/sh\npwd -P\n")?;
                fs::set_permissions(&npm, fs::Permissions::from_mode(0o755))?;
                let output = runtime.run_system_npm(&npm_path, None, "info", &[]).await?;
                let scratch_directory = paths::data_dir().join("package_manager/npm-work");
                assert_eq!(
                    String::from_utf8(output.stdout)?.trim(),
                    fs::canonicalize(scratch_directory)?.to_string_lossy(),
                );
                fs::remove_file(&npm)?;
            }
            Ok(())
        });
    }

    let directory = tempfile::tempdir()?;
    fake_node(directory.path(), "printf 'v22.0.0\\n'")?;
    run_child_test(
        "configured_runtime_keeps_node_available_when_npm_is_missing",
        directory.path(),
        directory.path(),
    )
}

#[test]
fn managed_npm_obtains_and_installs_packages() -> Result<()> {
    if env::var_os(CHILD).is_some() {
        let executor = gpui::ForegroundExecutor::new(Arc::new(gpui::TestDispatcher::new(0)))
            .background_executor();
        let directory = env::current_dir()?;
        paths::set_custom_data_dir(&directory.join("data").to_string_lossy());
        return smol::block_on(async {
            let npm_path = directory.join("npm");
            let authorize_command: AuthorizeResourceCommand =
                Rc::new(|_| panic!("system Node discovery must not request bundled npm approval"));
            let key = "example-language-server".to_owned();
            assert_eq!(
                serde_json::to_value(Npm::id(&key))?,
                serde_json::json!({"kind": "npm", "payload": {"name": "example-language-server"}})
            );
            assert_ne!(Npm::id(&key), Npm::id(&"another-language-server".into()));
            let mut context = npm_context(Some(directory.join("node")), npm_path.clone());
            let ResourceAcquisition::Ready { resource, .. } =
                Npm::obtain(&key, &context, authorize_command.clone()).await?
            else {
                anyhow::bail!("configured Node must be usable without npm");
            };
            assert_eq!(
                node_runtime::NodeBinaryPath
                    .run(&resource, &executor)
                    .await?,
                directory.join("node")
            );
            assert!(
                node_runtime::LatestNpmPackageVersion {
                    package: "test-package".into(),
                    requirement: None,
                }
                .run(&resource, &executor)
                .await
                .is_err()
            );

            fs::write(
                &npm_path,
                "#!/bin/sh\nif test \"$1\" = --version; then echo 11.0.0; exit; fi\nprintf '%s\\n' \"$@\" > \"$0.args\"\npwd -P > \"$0.cwd\"\n",
            )?;
            fs::set_permissions(&npm_path, fs::Permissions::from_mode(0o755))?;
            let ResourceAcquisition::Ready { resource, action } =
                Npm::obtain(&key, &context, authorize_command.clone()).await?
            else {
                anyhow::bail!("configured NPM must be ready");
            };
            assert!(action.is_none());
            let npm = resource;
            assert!(npm.is_current(&context));
            assert!(
                !directory.join("npm.args").exists(),
                "discovery must not run npm"
            );

            let node_path = context.node_path.take();
            assert!(!npm.is_current(&context));
            assert!(
                Npm::obtain(&key, &context, authorize_command.clone())
                    .await
                    .is_err()
            );
            let installation_directory = directory.join("language server");
            fs::create_dir(&installation_directory)?;
            let install = || InstallNpmPackages {
                directory: installation_directory.clone(),
                packages: vec![
                    ("@example/server".into(), "1.2.3".into()),
                    ("another-package".into(), "4.5.6".into()),
                ],
            };
            let description = install().permission_command().description().to_string();
            for detail in [
                "@example/server",
                "1.2.3",
                "another-package",
                "4.5.6",
                installation_directory.to_str().expect("UTF-8 test path"),
            ] {
                assert!(description.contains(detail), "{description}");
            }
            install().run(&npm, &executor).await?;
            let arguments = fs::read_to_string(directory.join("npm.args"))?;
            let arguments = arguments.lines().collect::<Vec<_>>();
            assert!(
                arguments.starts_with(&[
                    "--prefix",
                    installation_directory.to_str().expect("UTF-8 test path"),
                    "install",
                ]),
                "{arguments:?}"
            );
            assert!(
                arguments.windows(2).any(
                    |arguments| arguments == ["@example/server@1.2.3", "another-package@4.5.6"]
                ),
                "{arguments:?}"
            );
            assert_eq!(
                fs::read_to_string(directory.join("npm.cwd"))?.trim(),
                fs::canonicalize(&installation_directory)?.to_string_lossy()
            );

            fs::write(
                &npm_path,
                "#!/bin/sh\nif test \"$1\" = --version; then echo 11.0.0; exit; fi\necho 'installation failed' >&2\nexit 7\n",
            )?;
            let error = install()
                .run(&npm, &executor)
                .await
                .expect_err("npm failure propagates");
            assert!(error.to_string().contains("installation failed"));
            context.node_path = node_path;
            assert!(matches!(
                Npm::obtain(&key, &context, authorize_command.clone()).await?,
                ResourceAcquisition::Ready { .. }
            ));
            fs::write(
                directory.join("node"),
                "#!/bin/sh\necho 'broken node' >&2\nexit 7\n",
            )?;
            assert!(
                Npm::obtain(&key, &context, authorize_command.clone())
                    .await
                    .is_err()
            );
            Ok(())
        });
    }

    let directory = tempfile::tempdir()?;
    fake_node(directory.path(), "printf 'v22.0.0\\n'")?;
    run_child_test(
        "managed_npm_obtains_and_installs_packages",
        directory.path(),
        directory.path(),
    )
}

#[test]
fn missing_package_manager_requires_approval_without_downloading_node() -> Result<()> {
    if env::var_os(CHILD).is_some() {
        let directory = env::current_dir()?;
        paths::set_custom_data_dir(&directory.join("data").to_string_lossy());
        return smol::block_on(async {
            let mut context = npm_context(None, PathBuf::from("npm"));
            context.options.allow_path_lookup = true;
            assert!(acquire_system_npm(&context).await.is_err());

            let node = fake_node(&directory, "echo v22.0.0")?;
            context.node_path = Some(node.clone());
            context.preference = PackageManager::Pnpm;
            let npm = acquire_system_npm(&context).await?;
            assert_eq!(npm.runtime.binary_path().await?, node);
            let authorization = Rc::new(|command: ResourceCommand| {
                let ResourceCommand::InstallPackageManager(install) = &command else {
                    panic!("Unexpected approval request: {command:?}");
                };
                assert_eq!(install.manager, "pnpm");
                assert_eq!(install.installer, None);
                Box::pin(std::future::ready(Err(ResourceAccessError::CommandDenied(
                    command,
                )))) as futures::future::LocalBoxFuture<'static, _>
            });
            let command = InstallNpmPackages {
                directory,
                packages: vec![("test-package".into(), "1.0.0".into())],
            };
            let error = command
                .prepare(&npm, authorization)
                .await
                .expect_err("Installation denied");
            assert!(error.downcast_ref::<ResourceAccessError>().is_some());
            Ok(())
        });
    }

    let directory = tempfile::tempdir()?;
    run_child_test(
        "missing_package_manager_requires_approval_without_downloading_node",
        directory.path(),
        directory.path(),
    )
}

#[test]
fn discovers_node_without_npm_and_passes_the_search_path_to_the_probe() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let target = fake_node(
        &directory.path().join("target"),
        r#"
test "$1" = "--version" || exit 1
test "$PATH/node" = "$0" || exit 2
printf 'v22.0.0\n'
"#,
    )?;
    let node = directory.path().join("node");
    symlink(target, &node)?;
    let discovered = smol::block_on(SystemNode::discover(
        None,
        Some(directory.path().as_os_str().to_owned()),
    ))?;
    assert_eq!(discovered.path(), node);
    assert_eq!(discovered.version(), &Version::new(22, 0, 0));
    Ok(())
}

#[test]
fn empty_path_entry_runs_the_node_in_the_working_directory() -> Result<()> {
    if env::var_os(CHILD).is_some() {
        let discovered = smol::block_on(SystemNode::discover(None, Some("".into())))?;
        assert_eq!(discovered.version(), &Version::new(22, 0, 0));
        assert_eq!(discovered.path(), env::current_dir()?.join("node"));
        for search_path in [
            None,
            Some(env::current_dir()?.join("missing").into_os_string()),
        ] {
            assert!(matches!(
                smol::block_on(SystemNode::discover(None, search_path)),
                Err(NodeDiscoveryError::NotFound { .. })
            ));
        }
        return Ok(());
    }

    let directory = tempfile::tempdir()?;
    fake_node(directory.path(), "printf 'v22.0.0\\n'")?;
    let inherited_path = directory.path().join("other node");
    fake_node(&inherited_path, "printf 'v24.0.0\\n'")?;
    run_child_test(
        "empty_path_entry_runs_the_node_in_the_working_directory",
        directory.path(),
        &inherited_path,
    )
}

#[test]
fn absolute_node_paths_work_after_working_directory_is_removed() -> Result<()> {
    if env::var_os(CHILD).is_some() {
        let directory = env::current_dir()?;
        let node = directory.join("node");
        let removed_directory = directory.join("removed");
        fs::create_dir(&removed_directory)?;
        env::set_current_dir(&removed_directory)?;
        fs::remove_dir(&removed_directory)?;
        for (configured_path, search_path) in [
            (Some(node.clone()), None),
            (None, Some(directory.into_os_string())),
        ] {
            let discovered = smol::block_on(SystemNode::discover(configured_path, search_path))?;
            assert_eq!(discovered.path(), node);
            assert_eq!(discovered.version(), &Version::new(22, 0, 0));
        }
        return Ok(());
    }

    let directory = tempfile::tempdir()?;
    fake_node(directory.path(), "printf 'v22.0.0\\n'")?;
    run_child_test(
        "absolute_node_paths_work_after_working_directory_is_removed",
        directory.path(),
        directory.path(),
    )
}

#[test]
fn configured_node_takes_precedence_and_failed_overrides_do_not_fall_back() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let node = fake_node(&directory.path().join("path node"), "printf 'v22.0.0\\n'")?;
    let configured = fake_node(
        &directory.path().join("configured node"),
        "printf 'v24.1.0\\n'",
    )?;
    let search_path = node
        .parent()
        .expect("node directory")
        .as_os_str()
        .to_owned();
    let discovered = smol::block_on(SystemNode::discover(
        Some(configured.clone()),
        Some(search_path.clone()),
    ))?;
    assert_eq!(discovered.path(), configured);
    assert_eq!(discovered.version(), &Version::new(24, 1, 0));

    fake_node(
        configured.parent().expect("configured directory"),
        "printf 'v20.0.0\\n'",
    )?;
    assert!(matches!(
        smol::block_on(SystemNode::discover(
            Some(configured.clone()),
            Some(search_path.clone())
        )),
        Err(NodeDiscoveryError::TooOld { path, .. }) if path == configured
    ));
    fs::remove_file(&configured)?;
    assert!(matches!(
        smol::block_on(SystemNode::discover(Some(configured), Some(search_path))),
        Err(NodeDiscoveryError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn path_order_is_preserved_when_the_first_node_is_too_old() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    let old = fake_node(&first, "printf 'v21.7.3\\n'")?;
    fake_node(&second, "printf 'v24.0.0\\n'")?;
    assert!(matches!(
        smol::block_on(SystemNode::discover(None, Some(env::join_paths([first, second])?))),
        Err(NodeDiscoveryError::TooOld { path, .. }) if path == old
    ));
    Ok(())
}

#[test]
fn reports_execution_failures_with_the_executable_path() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let node = fake_node(
        directory.path(),
        "printf 'v22.0.0\\n'; printf 'broken installation' >&2; exit 7",
    )?;
    let error =
        smol::block_on(SystemNode::discover(Some(node.clone()), None)).expect_err("nonzero exit");
    assert!(
        matches!(&error, NodeDiscoveryError::UnsuccessfulExit { path, output }
        if path == &node && output.status.code() == Some(7))
    );
    assert!(error.to_string().contains("broken installation"));

    fs::write(&node, b"#!/nonexistent-node-interpreter\n")?;
    assert!(matches!(
        smol::block_on(SystemNode::discover(Some(node.clone()), None)),
        Err(NodeDiscoveryError::Probe { path, .. }) if path == node
    ));
    Ok(())
}

const CHILD: &str = "ZED_TEST_NODE_DISCOVERY_CHILD";

/// Isolates cwd and inherited PATH changes from the other tests.
fn run_child_test(test: &str, directory: &Path, inherited_path: &Path) -> Result<()> {
    let output = smol::block_on(
        util::command::new_command(env::current_exe()?)
            .args([
                "--exact",
                &format!("system_node_tests::{test}"),
                "--nocapture",
            ])
            .current_dir(directory)
            .env(CHILD, "1")
            .env("PATH", inherited_path)
            .output(),
    )?;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

fn fake_node(directory: &Path, body: &str) -> Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let path = directory.join("node");
    fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    Ok(path)
}
