use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use fs::{Fs, RemoveOptions};
use futures::TryStreamExt;
use gpui::{AsyncApp, Entity};
use managed_resources::{ManagedResourceCommand, ManagedResourceStore, ResourceExecutionBill};
use semver::{Version, VersionReq};

pub(crate) struct NpmPackageSpec<'a> {
    pub name: &'a str,
    pub install_argument: String,
    /// `None` means only npm can resolve the spec, so a healthy cache still needs an install.
    pub cache_requirement: Option<VersionReq>,
}

impl NpmPackageSpec<'_> {
    pub(crate) fn install_version<'a>(&'a self, version_override: Option<&'a str>) -> &'a str {
        version_override
            .or_else(|| split_npm_package_spec(&self.install_argument).1)
            .unwrap_or("latest")
    }

    pub async fn ensure_installed(
        self,
        install_dir: &Path,
        fs: &Arc<dyn Fs>,
        managed_resources: &Entity<ManagedResourceStore>,
        bill: ResourceExecutionBill,
        project: &node_runtime::NpmProjectEnvironment,
        version_override: Option<&str>,
        reinstall: bool,
        cx: &mut AsyncApp,
    ) -> Result<PathBuf> {
        fs.create_dir(install_dir).await?;
        let node_modules_dir = install_dir.join("node_modules");
        let cached = self
            .cached_executable(fs.as_ref(), &node_modules_dir, version_override)
            .await;
        let repair = match cached {
            Ok(Some(executable)) if !reinstall => return Ok(executable),
            Ok(_) => None,
            Err(error) => {
                log::warn!("Unusable cached npm package {}: {error:#}", self.name);
                Some((fs.clone(), node_modules_dir.clone()))
            }
        };
        let version = self.install_version(version_override);
        ManagedResourceStore::execute::<node_runtime::Npm, _>(
            managed_resources,
            "node".into(),
            project.command(InstallNpmPackage {
                command: node_runtime::InstallNpmPackages {
                    directory: install_dir.to_path_buf(),
                    packages: vec![(self.name.into(), version.into())],
                },
                repair,
            }),
            bill,
            cx,
        )
        .await??;
        package_executable(fs.as_ref(), &node_modules_dir, self.name).await
    }

    async fn cached_executable(
        &self,
        fs: &dyn Fs,
        node_modules_dir: &Path,
        version_override: Option<&str>,
    ) -> Result<Option<PathBuf>> {
        let installed =
            node_runtime::read_package_installed_version(node_modules_dir.to_path_buf(), self.name)
                .await?
                .context("npm package is not installed")?;
        let executable = package_executable(fs, node_modules_dir, self.name).await?;
        let matches = match version_override {
            Some(version) => Version::parse(version).is_ok_and(|version| installed == version),
            None => self
                .cache_requirement
                .as_ref()
                .is_some_and(|requirement| requirement.matches(&installed)),
        };
        Ok(matches.then_some(executable))
    }
}

pub fn split_npm_package_spec(package_spec: &str) -> (&str, Option<&str>) {
    package_spec
        .rsplit_once('@')
        .filter(|(name, _)| !name.is_empty())
        .map_or((package_spec, None), |(name, version)| {
            (name, Some(version))
        })
}

static INSTALL_LOCKS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Arc<async_lock::Mutex<()>>>>> =
    LazyLock::new(Default::default);

pub(crate) fn install_lock(install_dir: &Path) -> Arc<async_lock::Mutex<()>> {
    INSTALL_LOCKS
        .lock()
        .entry(install_dir.to_path_buf())
        .or_default()
        .clone()
}

struct InstallNpmPackage {
    command: node_runtime::InstallNpmPackages,
    repair: Option<(Arc<dyn Fs>, PathBuf)>,
}

impl ManagedResourceCommand<node_runtime::Npm> for InstallNpmPackage {
    type Output = Result<()>;

    fn command_kind(&self) -> node_runtime::NpmCommandKind {
        self.command.command_kind()
    }

    fn permission_command(&self) -> managed_resources::ResourceCommand {
        self.command.permission_command()
    }

    async fn prepare(
        &self,
        resource: &node_runtime::Npm,
        authorize_command: managed_resources::AuthorizeResourceCommand,
    ) -> Result<()> {
        self.command.prepare(resource, authorize_command).await
    }

    async fn run(
        self,
        resource: &node_runtime::Npm,
        executor: &gpui::BackgroundExecutor,
    ) -> Self::Output {
        // npm may trust its hidden lockfile instead of repairing missing files. Clear the
        // unusable installation only after Install is approved, not while checking the cache.
        if let Some((fs, node_modules_dir)) = self.repair {
            fs.remove_dir(
                &node_modules_dir,
                RemoveOptions {
                    recursive: true,
                    ignore_if_not_exists: true,
                },
            )
            .await
            .with_context(|| format!("removing {node_modules_dir:?}"))?;
        }
        self.command.run(resource, executor).await?;
        Ok(())
    }
}

async fn package_executable(
    fs: &dyn Fs,
    node_modules_dir: &Path,
    package_name: &str,
) -> Result<PathBuf> {
    check_package_manifests(fs, node_modules_dir).await?;
    let executable =
        node_runtime::read_package_executable(node_modules_dir.to_path_buf(), package_name).await?;
    ensure!(
        fs.is_file(&executable).await,
        "missing npm executable {executable:?}"
    );
    Ok(executable)
}

// An interrupted install can leave a dependency without a manifest even when npm's
// hidden lockfile says it's installed. Node then incorrectly looks for `index.js`.
async fn check_package_manifests(fs: &dyn Fs, node_modules_dir: &Path) -> Result<()> {
    let mut directories = vec![node_modules_dir.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let mut entries = fs.read_dir(&directory).await?;
        while let Some(entry) = entries.try_next().await? {
            let name = entry.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with('.') || !fs.is_dir(&entry).await {
                continue;
            }
            if directory == node_modules_dir && name.starts_with('@') {
                directories.push(entry);
            } else {
                ensure!(
                    fs.is_file(&entry.join("package.json")).await,
                    "npm package at {entry:?} is missing its package.json"
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn checks_scoped_packages_but_ignores_npm_metadata(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let root = Path::new("/node_modules");
        fs.insert_tree(
            root,
            serde_json::json!({
                ".bin": {},
                "dep": { "package.json": "{}", "lib": {} },
                "@scope": { ".partial": {}, "server": { "package.json": "{}" } },
            }),
        )
        .await;
        check_package_manifests(fs.as_ref(), root)
            .await
            .expect("healthy install");
        fs.create_dir(&root.join("@scope/broken"))
            .await
            .expect("incomplete dependency");
        assert!(check_package_manifests(fs.as_ref(), root).await.is_err());
    }
}
