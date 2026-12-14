mod artifact;

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

const SOURCE: &str = "https://codeload.github.com/ggml-org/llama.cpp/tar.gz/58bd04a058809625c626f84ca2b0158481fa8006";
const SOURCE_SHA256: &str = "ebab783358365de81bab7883420a4c514745cbba1b7a9386ba51d8241f1f9983";

fn run(command: &mut Command) {
    let status = command
        .status()
        .unwrap_or_else(|failure| panic!("{command:?}: {failure}"));
    assert!(status.success(), "{command:?}: {status}");
}

fn source_dir(out: &Path, metal: bool) -> PathBuf {
    let source = out.join("llama-b12925");
    let ready = source.join(SOURCE_SHA256);
    let patch = if metal {
        include_bytes!("llama-metal.patch").as_slice()
    } else {
        &[]
    };
    let prepared = fs::read(&ready).is_ok_and(|marker| marker == patch);
    let expected = artifact::sha256(SOURCE_SHA256);
    let archive = match env::var_os("MK_EMBED_LLAMA_ARCHIVE") {
        Some(path) => {
            let archive = PathBuf::from(path);
            println!("cargo:rerun-if-changed={}", archive.display());
            artifact::verify(&archive, expected);
            archive
        }
        None if prepared => return source,
        None => {
            let archive = out.join("llama-b12925.tar.gz");
            artifact::fetch(&archive, SOURCE, expected);
            archive
        }
    };
    if !prepared {
        fs::create_dir_all(&source).expect("create native source directory");
        if ready.exists() {
            fs::remove_file(&ready).expect("invalidate native source preparation marker");
        }
        run(Command::new("tar")
            .args(["-xzf"])
            .arg(&archive)
            .args(["--strip-components=1", "-C"])
            .arg(&source));
        if metal {
            run(Command::new("patch")
                .current_dir(&source)
                .args(["-f", "-F", "0", "-p1", "-i"])
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("llama-metal.patch")));
        }
        fs::write(&ready, patch).expect("mark verified native source preparation complete");
    }
    source
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=artifact.rs");
    println!("cargo:rerun-if-changed=llama-metal.patch");
    for name in [
        "MK_EMBED_LLAMA_ARCHIVE",
        "LIBCLANG_PATH",
        "ANDROID_NDK_HOME",
        "ANDROID_PLATFORM",
        "CARGO_NDK_SYSROOT_PATH",
        "CARGO_NDK_SYSROOT_LIBS_PATH",
        "IPHONEOS_DEPLOYMENT_TARGET",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    let build = out.join("build");
    let lib = out.join("lib");
    let os = env::var("CARGO_CFG_TARGET_OS").expect("Cargo target OS");
    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("Cargo target architecture");
    let target = env::var("TARGET").expect("Cargo target triple");
    let metal = env::var_os("CARGO_FEATURE_METAL").is_some();
    assert!(
        !metal || matches!(os.as_str(), "ios" | "macos"),
        "Metal requires an Apple target"
    );
    let source = source_dir(&out, metal);
    let mut cmake = Command::new("cmake");
    cmake
        .arg("-S")
        .arg(&source)
        .arg("-B")
        .arg(&build)
        .args([
            "-G",
            "Ninja",
            "-DCMAKE_BUILD_TYPE=Release",
            "-DCMAKE_POSITION_INDEPENDENT_CODE=ON",
            "-DBUILD_SHARED_LIBS=OFF",
            "-DGGML_BACKEND_DL=OFF",
            "-DGGML_NATIVE=OFF",
            "-DGGML_BLAS=OFF",
            "-DGGML_ACCELERATE=OFF",
            "-DGGML_OPENMP=OFF",
            "-DGGML_CPU_ALL_VARIANTS=OFF",
            "-DGGML_CPU_KLEIDIAI=OFF",
            "-DLLAMA_BUILD_COMMON=OFF",
            "-DLLAMA_BUILD_TESTS=OFF",
            "-DLLAMA_BUILD_EXAMPLES=OFF",
            "-DLLAMA_BUILD_TOOLS=OFF",
            "-DLLAMA_BUILD_SERVER=OFF",
            "-DLLAMA_BUILD_APP=OFF",
            "-DLLAMA_BUILD_MTMD=OFF",
            "-DLLAMA_OPENSSL=OFF",
        ])
        .arg(format!(
            "-DCMAKE_ARCHIVE_OUTPUT_DIRECTORY={}",
            lib.display()
        ))
        .arg(if metal {
            "-DGGML_METAL=ON"
        } else {
            "-DGGML_METAL=OFF"
        })
        .arg(if metal {
            "-DGGML_METAL_EMBED_LIBRARY=ON"
        } else {
            "-DGGML_METAL_EMBED_LIBRARY=OFF"
        });
    if arch == "x86_64" {
        cmake.args([
            "-DGGML_AVX=OFF",
            "-DGGML_AVX2=OFF",
            "-DGGML_BMI2=OFF",
            "-DGGML_FMA=OFF",
            "-DGGML_F16C=OFF",
        ]);
    }
    let mut clang = bindgen::Builder::default()
        .header(source.join("include/llama.h").to_str().expect("UTF-8 header path"))
        .clang_arg(format!("-I{}", source.join("ggml/include").display()))
        .allowlist_function("llama_(backend_init|log_set|model_default_params|model_load_from_file|model_free|model_get_vocab|model_n_embd_out|model_n_ctx_train|max_parallel_sequences|context_default_params|init_from_model|free|n_ctx_seq|n_batch|get_memory|memory_clear|tokenize|batch_ext_(init|free|clear|add_token|set_pos|set_output_embd)|process|synchronize|get_embeddings_seq|set_abort_callback)")
        .allowlist_function("ggml_backend_reg_(by_name|get_proc_address)")
        .prepend_enum_name(false)
        .layout_tests(false);

    if metal {
        clang = clang
            .header(source.join("ggml/include/ggml-metal.h").to_str().expect("UTF-8 header path"))
            .allowlist_function("ggml_backend_(metal_init|metal_set_abort_callback|alloc_ctx_tensors|graph_compute|buffer_free|free)")
            .allowlist_function("ggml_(init|new_tensor_1d|sqr|new_graph_custom|build_forward_expand|free)");
    }

    match os.as_str() {
        "ios" => {
            let sdk = if target.ends_with("-sim") {
                "iphonesimulator"
            } else {
                "iphoneos"
            };
            let deployment =
                env::var("IPHONEOS_DEPLOYMENT_TARGET").unwrap_or_else(|_| "27.0".into());
            cmake
                .args([
                    "-DCMAKE_SYSTEM_NAME=iOS",
                    "-DCMAKE_OSX_ARCHITECTURES=arm64",
                    "-DGGML_METAL_TARGET_OS=ios",
                ])
                .arg(format!("-DCMAKE_OSX_SYSROOT={sdk}"))
                .arg(format!("-DCMAKE_OSX_DEPLOYMENT_TARGET={deployment}"));
            let result = Command::new("xcrun")
                .args(["--sdk", sdk, "--show-sdk-path"])
                .output()
                .expect("locate iOS SDK");
            assert!(
                result.status.success(),
                "xcrun could not locate the {sdk} SDK"
            );
            let sysroot = String::from_utf8(result.stdout).expect("UTF-8 SDK path");
            let suffix = if sdk == "iphonesimulator" {
                "-simulator"
            } else {
                ""
            };
            clang = clang
                .clang_args(["-isysroot", sysroot.trim()])
                .clang_arg(format!("--target=arm64-apple-ios{deployment}{suffix}"));
        }
        "android" => {
            let ndk = PathBuf::from(
                env::var_os("ANDROID_NDK_HOME").expect("set ANDROID_NDK_HOME and use cargo ndk"),
            );
            let api = env::var("ANDROID_PLATFORM").expect("use cargo ndk --platform 34");
            let sysroot = env::var("CARGO_NDK_SYSROOT_PATH").expect("cargo ndk C header sysroot");
            let abi = if arch == "aarch64" {
                cmake.arg("-DGGML_CPU_ARM_ARCH=armv8-a");
                "arm64-v8a"
            } else {
                assert_eq!(arch, "x86_64", "unsupported Android ABI");
                cmake.arg("-DGGML_SSE42=ON");
                "x86_64"
            };
            cmake
                .arg(format!(
                    "-DCMAKE_TOOLCHAIN_FILE={}",
                    ndk.join("build/cmake/android.toolchain.cmake").display()
                ))
                .arg(format!("-DANDROID_ABI={abi}"))
                .arg(format!("-DANDROID_PLATFORM=android-{api}"))
                .arg("-DANDROID_STL=c++_static");
            clang = clang.clang_args([
                format!("--target={target}{api}"),
                format!("--sysroot={sysroot}"),
            ]);
        }
        "linux" | "macos" => {}
        _ => panic!("mk-embed native build is unavailable for {target}"),
    }
    clang
        .generate()
        .expect("generate Rust bindings from pinned llama.h")
        .write_to_file(out.join("llama.rs"))
        .expect("write Rust bindings");
    run(&mut cmake);
    run(Command::new("cmake")
        .arg("--build")
        .arg(&build)
        .args(["--target", "llama", "--parallel"])
        .arg(env::var("NUM_JOBS").expect("Cargo build jobs")));

    println!("cargo:rustc-link-search=native={}", lib.display());
    for library in ["llama", "ggml", "ggml-cpu", "ggml-base"] {
        println!("cargo:rustc-link-lib=static={library}");
    }
    if metal {
        println!("cargo:rustc-link-lib=static=ggml-metal");
        for framework in ["Foundation", "Metal", "MetalKit"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    match os.as_str() {
        "android" => {
            let sysroot_libs =
                env::var("CARGO_NDK_SYSROOT_LIBS_PATH").expect("cargo ndk C++ library path");
            println!("cargo:rustc-link-search=native={sysroot_libs}");
            println!("cargo:rustc-link-lib=static=c++_static");
            println!("cargo:rustc-link-lib=static=c++abi");
        }
        "ios" | "macos" => println!("cargo:rustc-link-lib=c++"),
        "linux" => println!("cargo:rustc-link-lib=stdc++"),
        _ => unreachable!(),
    }
}
