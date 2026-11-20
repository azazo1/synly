use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OpusLinkPreference {
    PreferStatic,
    PreferDynamic,
}

#[derive(Debug)]
struct ResolvedOpusLib {
    dir: PathBuf,
    lib_name: String,
    link_statically: bool,
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=ui/app.slint");
    println!("cargo:rerun-if-changed=ui/input-screen-mock.slint");
    println!("cargo:rerun-if-changed=assets/windows/synly.manifest");
    println!("cargo:rerun-if-changed=assets/windows/synly.ico");
    slint_build::compile("ui/app.slint").expect("failed to compile Slint UI");
    emit_build_version();
    emit_distribution_form();
    emit_fake_dist_cfg();
    for key in [
        "OPUS_DIR",
        "OPUS_LIB_DIR",
        "OPUS_LIB_NAME",
        "OPUS_STATIC",
        "VCPKG_ROOT",
        "VCPKG_INSTALLATION_ROOT",
        "VCPKG_DEFAULT_TRIPLET",
    ] {
        println!("cargo:rerun-if-env-changed={key}");
    }

    let target = env::var("TARGET").unwrap_or_default();
    embed_windows_resources(&target);
    link_opus(&target, opus_link_preference());
    link_sdl2_if_enabled();

    if target.contains("apple-darwin") {
        build_macos_native();
    }
}

/// 把 `SYNLY_BUILD_VERSION` 注入编译产物. 未设置时为 `dev-build`, 不读取 `.git`.
/// 发布路径由 `scripts/build-version.sh` 或 CI 计算后写入该环境变量.
fn emit_build_version() {
    println!("cargo:rerun-if-env-changed=SYNLY_BUILD_VERSION");
    let version = env::var("SYNLY_BUILD_VERSION")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "dev-build".to_string());
    println!("cargo:rustc-env=SYNLY_BUILD_VERSION={version}");
}

fn link_sdl2_if_enabled() {
    if env::var_os("CARGO_FEATURE_SDL2_AUDIO").is_none() {
        return;
    }
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rerun-if-env-changed=SDL2_LIB_DIR");
    println!("cargo:rerun-if-env-changed=SYNLY_BUNDLE_SDL");
    println!("cargo:rerun-if-env-changed=VCPKG_ROOT");
    println!("cargo:rerun-if-env-changed=VCPKG_INSTALLATION_ROOT");
    println!("cargo:rerun-if-env-changed=VCPKG_DEFAULT_TRIPLET");
    let target = env::var("TARGET").unwrap_or_default();
    if target.contains("windows") {
        link_sdl2_windows(&target);
    } else {
        link_sdl2_pkg_config();
    }
    if env_flag_enabled("SYNLY_BUNDLE_SDL") && target.contains("linux") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
    }
}

fn link_sdl2_pkg_config() {
    let output = Command::new("pkg-config")
        .args(["--libs-only-L", "--libs-only-l", "sdl2"])
        .output()
        .expect("sdl2-audio requires pkg-config");
    if !output.status.success() {
        panic!("sdl2-audio requires pkg-config metadata for sdl2");
    }
    let flags = String::from_utf8(output.stdout).expect("pkg-config returned non-UTF8 SDL2 flags");
    let mut saw_library = false;
    for flag in flags.split_whitespace() {
        if let Some(path) = flag.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={path}");
        } else if let Some(name) = flag.strip_prefix("-l") {
            saw_library = true;
            println!("cargo:rustc-link-lib={name}");
        }
    }
    if !saw_library {
        panic!("pkg-config returned no SDL2 library flag");
    }
}

fn link_sdl2_windows(target: &str) {
    if let Some(dir) = env::var_os("SDL2_LIB_DIR").map(PathBuf::from) {
        if dir.is_dir() {
            println!("cargo:rustc-link-search=native={}", dir.display());
            println!("cargo:rustc-link-lib=SDL2");
            return;
        }
        panic!("SDL2_LIB_DIR does not exist: {}", dir.display());
    }
    if let Some(dir) = find_vcpkg_sdl2_lib_dir(target) {
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=SDL2");
        return;
    }
    panic!("sdl2-audio on Windows requires SDL2.lib via SDL2_LIB_DIR or vcpkg sdl2:x64-windows");
}

fn find_vcpkg_sdl2_lib_dir(target: &str) -> Option<PathBuf> {
    let root = env::var_os("VCPKG_ROOT")
        .or_else(|| env::var_os("VCPKG_INSTALLATION_ROOT"))
        .map(PathBuf::from)?;
    let mut triplets = vec![
        default_vcpkg_triplet(target, false),
        "x64-windows".to_string(),
        "arm64-windows".to_string(),
    ];
    if let Ok(explicit) = env::var("VCPKG_DEFAULT_TRIPLET") {
        triplets.insert(0, explicit);
    }
    triplets.dedup();
    for triplet in triplets {
        let dir = root.join("installed").join(&triplet).join("lib");
        if dir.join("SDL2.lib").is_file() {
            return Some(dir);
        }
    }
    None
}

/// 把 `SYNLY_DISTRIBUTION_FORM` 注入编译产物, 默认按便携形态处理.
///
/// 只有 `just dist` / `just fake-dist` 与 CI 发布构建注入 `installer`, 日常构建与直接运行
/// 的二进制都不是安装版, 更新落地方式与资产匹配因此不同.
fn emit_distribution_form() {
    println!("cargo:rerun-if-env-changed=SYNLY_DISTRIBUTION_FORM");
    let form = env::var("SYNLY_DISTRIBUTION_FORM")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "portable".to_string());
    match form.as_str() {
        "installer" | "portable" => {}
        other => panic!("unsupported SYNLY_DISTRIBUTION_FORM: {other}"),
    }
    println!("cargo:rustc-env=SYNLY_DISTRIBUTION_FORM={form}");
}

fn emit_fake_dist_cfg() {
    println!("cargo:rerun-if-env-changed=SYNLY_FAKE_DIST");
    println!("cargo:rustc-check-cfg=cfg(synly_fake_dist)");
    if env_flag_enabled("SYNLY_FAKE_DIST") {
        println!("cargo:rustc-cfg=synly_fake_dist");
    }
}

fn env_flag_enabled(key: &str) -> bool {
    match env::var(key) {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        ),
        Err(_) => false,
    }
}

#[cfg(windows)]
fn embed_windows_resources(target: &str) {
    if !target.contains("windows-msvc") {
        return;
    }

    let mut resource = winresource::WindowsResource::new();
    resource.set_icon("assets/windows/synly.ico");
    resource
        .compile()
        .expect("failed to embed Windows application resources");

    let manifest = Path::new("assets/windows/synly.manifest")
        .canonicalize()
        .expect("failed to locate Windows application manifest");
    println!("cargo:rustc-link-arg-bin=synly=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bin=synly=/MANIFESTUAC:NO");
    println!(
        "cargo:rustc-link-arg-bin=synly=/MANIFESTINPUT:{}",
        manifest.display()
    );
}

#[cfg(not(windows))]
fn embed_windows_resources(_target: &str) {}

fn opus_link_preference() -> OpusLinkPreference {
    match env::var("OPUS_STATIC") {
        Ok(value) if is_disabled_env_value(&value) => OpusLinkPreference::PreferDynamic,
        Ok(_) | Err(_) => OpusLinkPreference::PreferStatic,
    }
}

fn is_disabled_env_value(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn link_opus(target: &str, preference: OpusLinkPreference) {
    if let Some(resolved) = manual_opus_link(target, preference) {
        emit_opus_link(&resolved);
        return;
    }

    if target.contains("windows") {
        link_opus_windows(target, preference);
    } else {
        link_opus_pkg_config(preference);
    }
}

fn emit_opus_link(resolved: &ResolvedOpusLib) {
    println!("cargo:rustc-link-search=native={}", resolved.dir.display());
    emit_opus_link_name(&resolved.lib_name, resolved.link_statically);
}

fn emit_opus_link_name(lib_name: &str, link_statically: bool) {
    if link_statically {
        println!("cargo:rustc-link-lib=static={lib_name}");
    } else {
        println!("cargo:rustc-link-lib={lib_name}");
    }
}

fn manual_opus_link(target: &str, preference: OpusLinkPreference) -> Option<ResolvedOpusLib> {
    let lib_name = env::var("OPUS_LIB_NAME").unwrap_or_else(|_| "opus".to_string());

    if let Some(dir) = env::var_os("OPUS_LIB_DIR") {
        let candidate = PathBuf::from(dir);
        if candidate.is_dir() {
            return Some(resolve_manual_opus_dir(
                candidate, lib_name, target, preference,
            ));
        }

        println!(
            "cargo:warning=synly ignored OPUS_LIB_DIR because it does not exist: {}",
            candidate.display()
        );
    }

    if let Some(opus_dir) = env::var_os("OPUS_DIR") {
        let base = PathBuf::from(opus_dir);
        for candidate in [base.join("lib"), base.join("lib64"), base.clone()] {
            if candidate.is_dir() {
                return Some(resolve_manual_opus_dir(
                    candidate,
                    lib_name.clone(),
                    target,
                    preference,
                ));
            }
        }

        println!(
            "cargo:warning=synly ignored OPUS_DIR because it does not contain a usable library directory: {}",
            base.display()
        );
    }

    None
}

fn resolve_manual_opus_dir(
    dir: PathBuf,
    lib_name: String,
    target: &str,
    preference: OpusLinkPreference,
) -> ResolvedOpusLib {
    let link_statically = matches!(preference, OpusLinkPreference::PreferStatic)
        && manual_static_link_available(&dir, &lib_name, target);

    if matches!(preference, OpusLinkPreference::PreferStatic) && !link_statically {
        println!(
            "cargo:warning=synly found Opus in {} but could not confirm a static library; falling back to the default linker mode",
            dir.display()
        );
    }

    ResolvedOpusLib {
        dir,
        lib_name,
        link_statically,
    }
}

fn manual_static_link_available(dir: &Path, lib_name: &str, target: &str) -> bool {
    if target.contains("windows") {
        return windows_dir_looks_static(dir)
            || candidate_windows_static_lib_names(lib_name)
                .into_iter()
                .any(|name| dir.join(format!("{name}.lib")).is_file());
    }

    [format!("lib{lib_name}.a"), format!("{lib_name}.a")]
        .into_iter()
        .any(|name| dir.join(name).is_file())
}

fn windows_dir_looks_static(dir: &Path) -> bool {
    dir.to_string_lossy()
        .replace('\\', "/")
        .contains("windows-static")
}

fn candidate_windows_static_lib_names(default_lib_name: &str) -> Vec<String> {
    let mut names = vec![
        format!("{default_lib_name}_static"),
        format!("lib{default_lib_name}_static"),
    ];
    names.dedup();
    names
}

fn link_opus_windows(target: &str, preference: OpusLinkPreference) {
    let default_lib_name = env::var("OPUS_LIB_NAME").unwrap_or_else(|_| "opus".to_string());
    if let Some(resolved) = find_vcpkg_opus(target, &default_lib_name, preference) {
        emit_opus_link(&resolved);
        return;
    }

    emit_opus_link_name(&default_lib_name, false);
    println!(
        "cargo:warning=synly could not locate an Opus library automatically; set OPUS_LIB_DIR/OPUS_LIB_NAME or VCPKG_ROOT if link fails"
    );
}

fn find_vcpkg_opus(
    target: &str,
    default_lib_name: &str,
    preference: OpusLinkPreference,
) -> Option<ResolvedOpusLib> {
    let root = env::var_os("VCPKG_ROOT")
        .or_else(|| env::var_os("VCPKG_INSTALLATION_ROOT"))
        .map(PathBuf::from)?;

    let target_features = env::var("CARGO_CFG_TARGET_FEATURE").unwrap_or_default();
    let mut triplets =
        candidate_vcpkg_triplets(target, target_features.contains("crt-static"), preference);
    if let Ok(explicit) = env::var("VCPKG_DEFAULT_TRIPLET") {
        triplets.insert(0, explicit);
    }
    triplets.dedup();

    for triplet in triplets {
        let installed = root.join("installed").join(&triplet);
        let link_statically = triplet.contains("-static");
        let mut search_dirs = vec![installed.join("lib")];

        if !target.contains("windows-msvc") {
            search_dirs.push(installed.join("debug").join("lib"));
        }

        for dir in search_dirs {
            if !dir.is_dir() {
                continue;
            }

            for lib_name in candidate_windows_lib_names(default_lib_name, link_statically) {
                let file = dir.join(format!("{lib_name}.lib"));
                if file.is_file() {
                    return Some(ResolvedOpusLib {
                        dir,
                        lib_name,
                        link_statically,
                    });
                }
            }
        }
    }

    None
}

fn candidate_vcpkg_triplets(
    target: &str,
    crt_static: bool,
    preference: OpusLinkPreference,
) -> Vec<String> {
    let default_dynamic = default_vcpkg_triplet(target, false);
    let default_static = default_vcpkg_triplet(target, true);
    let static_md = static_md_vcpkg_triplet(target);
    let mut triplets = Vec::new();

    match preference {
        OpusLinkPreference::PreferStatic => {
            // 静态库配动态 CRT 的 triplet 与 Rust MSVC 默认的 /MD 一致, 优先于静态 CRT 的
            // triplet, 否则链接器会同时看到 LIBCMT 和 MSVCRT 并报 LNK4098.
            if crt_static {
                triplets.push(default_static.clone());
                triplets.push(static_md.clone());
            } else {
                triplets.push(static_md.clone());
                triplets.push(default_static.clone());
            }
            triplets.push(default_dynamic.clone());
            triplets.push("x64-windows-static-md".to_string());
            triplets.push("x64-windows-static".to_string());
            triplets.push("x64-windows".to_string());
        }
        OpusLinkPreference::PreferDynamic => {
            triplets.push(default_dynamic.clone());
            triplets.push(static_md.clone());
            triplets.push(default_static.clone());
            triplets.push("x64-windows".to_string());
            triplets.push("x64-windows-static-md".to_string());
            triplets.push("x64-windows-static".to_string());
        }
    }

    if crt_static {
        triplets.insert(0, default_vcpkg_triplet(target, true));
    }

    triplets.dedup();
    triplets
}

/// 静态库配动态 CRT 的 vcpkg triplet, 与 Rust MSVC 默认的 /MD 匹配.
fn static_md_vcpkg_triplet(target: &str) -> String {
    format!("{}-windows-static-md", vcpkg_arch(target))
}

fn candidate_windows_lib_names(default_lib_name: &str, prefer_static_names: bool) -> Vec<String> {
    let base_names = vec![
        default_lib_name.to_string(),
        format!("lib{default_lib_name}"),
        format!("{default_lib_name}d"),
        format!("lib{default_lib_name}d"),
    ];
    let static_names = candidate_windows_static_lib_names(default_lib_name);
    let mut names = Vec::new();

    if prefer_static_names {
        names.extend(static_names);
        names.extend(base_names);
    } else {
        names.extend(base_names);
        names.extend(static_names);
    }

    names.dedup();
    names
}

fn default_vcpkg_triplet(target: &str, crt_static: bool) -> String {
    let arch = vcpkg_arch(target);

    if crt_static {
        format!("{arch}-windows-static")
    } else {
        format!("{arch}-windows")
    }
}

fn vcpkg_arch(target: &str) -> &'static str {
    if target.starts_with("x86_64") {
        "x64"
    } else if target.starts_with("aarch64") {
        "arm64"
    } else if target.starts_with("i686") || target.starts_with("i586") {
        "x86"
    } else {
        "x64"
    }
}

fn link_opus_pkg_config(preference: OpusLinkPreference) {
    if matches!(preference, OpusLinkPreference::PreferStatic) && try_link_opus_pkg_config(true) {
        return;
    }

    if try_link_opus_pkg_config(false) {
        if matches!(preference, OpusLinkPreference::PreferStatic) {
            println!(
                "cargo:warning=synly could not obtain static pkg-config flags for opus; falling back to the default linker mode"
            );
        }
        return;
    }

    panic!("pkg-config failed for opus");
}

fn try_link_opus_pkg_config(link_opus_statically: bool) -> bool {
    let mut command = Command::new("pkg-config");
    if link_opus_statically {
        command.arg("--static");
    }

    let output = match command.args(["--libs", "--cflags", "opus"]).output() {
        Ok(output) => output,
        Err(err) => {
            if link_opus_statically {
                println!(
                    "cargo:warning=synly failed to invoke pkg-config --static for opus ({err}); retrying without --static"
                );
                return false;
            }
            panic!("failed to invoke pkg-config for opus: {err}");
        }
    };

    if !output.status.success() {
        return false;
    }

    let flags = String::from_utf8(output.stdout).expect("pkg-config output was not valid UTF-8");
    parse_pkg_config_flags(&flags, link_opus_statically);
    true
}

fn parse_pkg_config_flags(flags: &str, link_opus_statically: bool) {
    for token in flags.split_whitespace() {
        if let Some(path) = token.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={path}");
        } else if let Some(lib) = token.strip_prefix("-l") {
            emit_opus_link_name(lib, link_opus_statically && is_opus_lib_name(lib));
        }
    }
}

fn is_opus_lib_name(lib_name: &str) -> bool {
    matches!(
        lib_name,
        "opus" | "libopus" | "opus_static" | "libopus_static"
    )
}

fn build_macos_native() {
    println!("cargo:rerun-if-changed=native/macos_audio_conversion.h");
    println!("cargo:rerun-if-changed=native/macos_capture_ring.h");
    println!("cargo:rerun-if-changed=native/macos_audio_ring.h");
    println!("cargo:rerun-if-changed=native/macos_playback_ring.h");
    println!("cargo:rerun-if-changed=native/macos_capture_health.h");
    println!("cargo:rerun-if-changed=native/macos_audio_changes.h");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is missing"));
    let sources = [
        PathBuf::from("native/macos_audio.m"),
        PathBuf::from("native/macos_awake.m"),
        PathBuf::from("native/macos_dock.m"),
        PathBuf::from("native/macos_permissions.m"),
    ];
    let objects = sources
        .iter()
        .map(|source| {
            let stem = source
                .file_stem()
                .and_then(|value| value.to_str())
                .expect("invalid macOS native source path");
            out_dir.join(format!("{stem}.o"))
        })
        .collect::<Vec<_>>();
    let lib = out_dir.join("libmacos_audio.a");

    for (source, object) in sources.iter().zip(&objects) {
        println!("cargo:rerun-if-changed={}", source.display());
        let status = Command::new("clang")
            .args(["-fobjc-arc", "-c"])
            .arg(source)
            .arg("-o")
            .arg(object)
            .status()
            .expect("failed to run clang for native macOS bridge");

        if !status.success() {
            panic!("clang failed to compile {}", source.display());
        }
    }

    let status = Command::new("ar")
        .arg("crs")
        .arg(&lib)
        .args(&objects)
        .status()
        .expect("failed to archive native macOS audio bridge");

    if !status.success() {
        panic!("ar failed to archive native macOS audio bridge");
    }

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=macos_audio");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=AVFoundation");
    println!("cargo:rustc-link-lib=framework=AudioToolbox");
    println!("cargo:rustc-link-lib=framework=CoreMedia");
    println!("cargo:rustc-link-lib=framework=CoreAudio");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=ApplicationServices");
    println!("cargo:rustc-link-lib=framework=CoreGraphics");
    println!("cargo:rustc-link-lib=framework=IOKit");
}
