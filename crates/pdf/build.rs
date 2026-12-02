use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=MK_PDFIUM_DIR");
    println!("cargo:rerun-if-changed=native/bindings.h");
    let root = PathBuf::from(env::var_os("MK_PDFIUM_DIR").expect(
        "set MK_PDFIUM_DIR to the static PDFium directory produced by crates/pdf/native/build.sh",
    ));
    let headers = root.join("include");
    let library = root.join("lib/libpdfium.a");
    assert!(
        library.is_file(),
        "missing static archive {}",
        library.display()
    );
    println!("cargo:rerun-if-changed={}", library.display());
    println!(
        "cargo:rustc-link-search=native={}",
        root.join("lib").display()
    );
    println!("cargo:rustc-link-lib=static=pdfium");

    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("Cargo target OS");
    match target_os.as_str() {
        "ios" | "macos" => {
            println!("cargo:rustc-link-lib=dylib=c++");
            println!("cargo:rustc-link-lib=framework=CoreGraphics");
            println!("cargo:rustc-link-lib=framework=CoreFoundation");
            if target_os == "macos" {
                println!("cargo:rustc-link-lib=framework=AppKit");
            }
        }
        "android" => {
            // Let the NDK's final linker resolve these once across all native crates.
            println!("cargo:rustc-link-lib=static:-bundle=c++_static");
            println!("cargo:rustc-link-lib=static:-bundle=c++abi");
            println!("cargo:rustc-link-lib=dylib=dl");
            println!("cargo:rustc-link-lib=dylib=m");
        }
        "linux" => println!("cargo:rustc-link-lib=dylib=stdc++"),
        target => panic!("unsupported PDFium target OS: {target}"),
    }

    bindgen::Builder::default()
        .header("native/bindings.h")
        .clang_arg(format!("-I{}", headers.display()))
        .allowlist_function(
            "FPDF_(InitLibrary|LoadCustomDocument|CloseDocument|GetLastError|GetPageCount|LoadPage|ClosePage)",
        )
        .allowlist_function("FPDFPage_(GetMediaBox|GetCropBox|GetRotation)")
        .allowlist_function(
            "FPDFText_(LoadPage|ClosePage|CountChars|GetText|IsGenerated|GetLooseCharBox|GetCharIndexFromTextIndex)",
        )
        .allowlist_var("FPDF_ERR_PASSWORD")
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate_comments(false)
        .generate()
        .expect("generate bindings from the installed PDFium headers")
        .write_to_file(PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory")).join("bindings.rs"))
        .expect("write PDFium bindings");
}
