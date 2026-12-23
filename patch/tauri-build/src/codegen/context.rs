// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

use anyhow::{Context, Result};
use std::{
  env::var,
  fs::{File, create_dir_all},
  io::{BufWriter, Write},
  path::{Path, PathBuf},
};
use tauri_codegen::{ContextData, context_codegen};
use tauri_utils::config::FrontendDist;

// TODO docs
/// A builder for generating a Tauri application context during compile time.
#[cfg_attr(docsrs, doc(cfg(feature = "codegen")))]
#[derive(Debug)]
pub struct CodegenContext {
  pub(crate) config_path: Option<PathBuf>,
  out_file: PathBuf,
  capabilities: Option<Vec<PathBuf>>,
}

impl Default for CodegenContext {
  fn default() -> Self {
    Self {
      config_path: None,
      out_file: PathBuf::from("tauri-build-context.rs"),
      capabilities: None,
    }
  }
}

impl CodegenContext {
  /// Create a new [`CodegenContext`] builder that is already filled with the default options.
  pub fn new() -> Self {
    Self::default()
  }

  /// Set the path to the `tauri.conf.json` (relative to the crate's directory).
  ///
  /// This defaults to a file called `tauri.conf.json` inside of the current working directory of
  /// the crate compiling; does not need to be set manually if that config file is in the same
  /// directory as your `Cargo.toml`.
  #[must_use]
  #[deprecated(since = "2.12.0", note = "Use `Attributes::config_path()` instead")]
  pub fn config_path(mut self, config_path: impl Into<PathBuf>) -> Self {
    self.config_path.replace(config_path.into());
    self
  }

  /// Sets the output file's path.
  ///
  /// **Note:** This path should be relative to the `OUT_DIR`.
  ///
  /// Don't set this if you are using [`tauri::tauri_build_context!`] as that helper macro
  /// expects the default value. This option can be useful if you are not using the helper and
  /// instead using [`std::include!`] on the generated code yourself.
  ///
  /// Defaults to `tauri-build-context.rs`.
  ///
  /// [`tauri::tauri_build_context!`]: https://docs.rs/tauri/latest/tauri/macro.tauri_build_context.html
  #[must_use]
  pub fn out_file(mut self, filename: PathBuf) -> Self {
    self.out_file = filename;
    self
  }

  /// Adds a capability file to the generated context.
  #[must_use]
  pub fn capability<P: AsRef<Path>>(mut self, path: P) -> Self {
    self
      .capabilities
      .get_or_insert_with(Default::default)
      .push(path.as_ref().to_path_buf());
    self
  }

  /// Generate the code and write it to the output file - returning the path it was saved to.
  ///
  /// Unless you are doing something special with this builder, you don't need to do anything with
  /// the returned output path.
  pub(crate) fn try_build(self) -> Result<PathBuf> {
    let (config, config_parent) = tauri_codegen::get_config(
      &self
        .config_path
        .unwrap_or_else(|| PathBuf::from("tauri.conf.json")),
    )?;

    // rerun if changed
    match &config.build.frontend_dist {
      Some(FrontendDist::Directory(p)) => {
        let dist_path = config_parent.join(p);
        if dist_path.exists() {
          println!("cargo:rerun-if-changed={}", dist_path.display());
          let mut pending = vec![dist_path];
          while let Some(dir) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
              continue;
            };
            for entry in entries.flatten() {
              let path = entry.path();
              println!("cargo:rerun-if-changed={}", path.display());
              if path.is_dir() {
                pending.push(path);
              }
            }
          }
        }
      }
      Some(FrontendDist::Files(files)) => {
        for path in files {
          println!(
            "cargo:rerun-if-changed={}",
            config_parent.join(path).display()
          );
        }
      }
      _ => (),
    }
    for icon in &config.bundle.icon {
      println!(
        "cargo:rerun-if-changed={}",
        config_parent.join(icon).display()
      );
    }
    if let Some(tray_icon) = config.app.tray_icon.as_ref().map(|t| &t.icon_path) {
      println!(
        "cargo:rerun-if-changed={}",
        config_parent.join(tray_icon).display()
      );
    }

    #[cfg(target_os = "macos")]
    {
      let info_plist_path = config_parent.join("Info.plist");
      if info_plist_path.exists() {
        println!("cargo:rerun-if-changed={}", info_plist_path.display());
      }

      if let Some(plist_path) = &config.bundle.macos.info_plist {
        let info_plist_path = config_parent.join(plist_path);
        if info_plist_path.exists() {
          println!("cargo:rerun-if-changed={}", info_plist_path.display());
        }
      }
    }

    let code = context_codegen(ContextData {
      dev: crate::is_dev(),
      config,
      config_parent,
      // it's very hard to have a build script for unit tests, so assume this is always called from
      // outside the tauri crate, making the ::tauri root valid.
      root: quote::quote!(::tauri),
      capabilities: self.capabilities,
      assets: None,
      test: false,
    })?;

    // get the full output file path
    let out = var("OUT_DIR")
      .map(PathBuf::from)
      .map(|path| path.join(&self.out_file))
      .with_context(|| "unable to find OUT_DIR during tauri-build")?;

    // make sure any nested directories in OUT_DIR are created
    let parent = out.parent().with_context(
      || "`Codegen` could not find the parent to `out_file` while creating the file",
    )?;
    create_dir_all(parent)?;

    // Vane 补丁：先写唯一临时文件再原子改名。
    // 原实现直接 File::create 目标路径：并发编译时另一个进程可能正持有该文件，
    // Windows 上直接报 "os error 5"（拒绝访问），CI 只能串行编译。
    let tmp = out.with_extension(format!(
      "{}tmp-{}",
      out.extension().map(|_| "tmp.").unwrap_or("tmp."),
      std::process::id()
    ));
    let write_result = (|| -> Result<()> {
      let mut file = File::create(&tmp).map(BufWriter::new).with_context(|| {
        format!(
          "Unable to create output file during tauri-build {}",
          tmp.display()
        )
      })?;
      writeln!(file, "{code}").with_context(|| {
        format!(
          "Unable to write tokenstream to out file during tauri-build {}",
          tmp.display()
        )
      })?;
      file.flush().ok();
      Ok(())
    })();
    if let Err(error) = write_result {
      let _ = std::fs::remove_file(&tmp);
      return Err(error);
    }
    if let Err(error) = std::fs::rename(&tmp, &out) {
      // 改名失败（目标被占用）时退回直接写：内容正确性优先。
      let _ = std::fs::remove_file(&tmp);
      let mut file = File::create(&out).map(BufWriter::new).with_context(|| {
        format!(
          "Unable to create output file during tauri-build {}",
          out.display()
        )
      })?;
      writeln!(file, "{code}").with_context(|| {
        format!(
          "Unable to write tokenstream to out file during tauri-build {}",
          out.display()
        )
      })?;
    }

    Ok(out)
  }
}
