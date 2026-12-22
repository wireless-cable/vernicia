//! Compiles the Blueprint files of `src/ui` to GtkBuilder files and packs them with `style.css` into the GResource
//! `vernicia.gresource`, prefix `/io/github/wireless_cable/Vernicia` (the path form of the app ID). A new `.blp`
//! file in `src/ui` or `src/ui/pages` needs no edit here.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

const UI: &str = "src/ui";

fn main() {
    println!("cargo:rerun-if-changed={UI}");
    let out = PathBuf::from(env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("ui");
    fs::create_dir_all(out.join("pages")).expect("cannot make the output folder");

    let mut blueprints = Vec::new();
    for dir in ["", "pages"] {
        for entry in fs::read_dir(Path::new(UI).join(dir)).expect("cannot read the ui folder") {
            let name = entry.expect("cannot read the ui folder").file_name();
            let name = name.to_str().expect("a ui file name is not UTF-8");
            if name.ends_with(".blp") {
                blueprints.push(Path::new(dir).join(name));
            }
        }
    }
    blueprints.sort();

    let status = Command::new("blueprint-compiler")
        .arg("batch-compile")
        .arg(&out)
        .arg(UI)
        .args(blueprints.iter().map(|b| Path::new(UI).join(b)))
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => panic!("blueprint-compiler failed ({s}). Its messages are above."),
        Err(e) => panic!(
            "cannot run blueprint-compiler ({e}). The build needs it for the .blp files: install the package \
             blueprint-compiler (Gentoo: dev-util/blueprint-compiler) and build again."
        ),
    }

    fs::copy(Path::new(UI).join("style.css"), out.join("style.css"))
        .expect("cannot copy style.css");
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<gresources>\n  <gresource prefix=\"/io/github/wireless_cable/Vernicia\">\n",
    );
    for b in &blueprints {
        xml += &format!("    <file>{}</file>\n", b.with_extension("ui").display());
    }
    xml += "    <file>style.css</file>\n  </gresource>\n</gresources>\n";
    let xml_path = out.join("vernicia.gresource.xml");
    fs::write(&xml_path, xml).expect("cannot write the GResource list");
    // glib-compile-resources directly: glib-build-tools marks the generated files in OUT_DIR as inputs, and cargo
    // then runs this script and builds the crate again on each build.
    let target = out.with_file_name("vernicia.gresource");
    let status = Command::new("glib-compile-resources")
        .arg("--sourcedir")
        .arg(&out)
        .arg("--target")
        .arg(&target)
        .arg(&xml_path)
        .status()
        .expect("cannot run glib-compile-resources (GLib)");
    assert!(
        status.success(),
        "glib-compile-resources failed ({status}). Its messages are above."
    );
}
