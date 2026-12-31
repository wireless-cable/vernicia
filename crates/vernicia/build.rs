//! Compiles the Blueprint files of `src/ui` to GtkBuilder files and packs them with `style.css` and the icons into the
//! GResource `vernicia.gresource`, prefix `/io/github/wireless_cable/Vernicia` (the path form of the app ID). A new
//! `.blp` file in `src/ui` or `src/ui/pages`, or a new icon in `src/ui/icons`, needs no edit here.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

const UI: &str = "src/ui";

fn main() {
    println!("cargo:rerun-if-changed={UI}");
    let out = PathBuf::from(env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("ui");
    fs::create_dir_all(out.join("pages")).expect("cannot make the output folder");

    // The dialog of the locked pictures belongs to the feature.
    let vault = env::var_os("CARGO_FEATURE_VAULT").is_some();
    let mut blueprints = Vec::new();
    for dir in ["", "pages"] {
        for entry in fs::read_dir(Path::new(UI).join(dir)).expect("cannot read the ui folder") {
            let name = entry.expect("cannot read the ui folder").file_name();
            let name = name.to_str().expect("a ui file name is not UTF-8");
            if name.ends_with(".blp") && (vault || name != "vault.blp") {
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
    // GTK looks in the folder `icons` of the resources of an application when the icon theme does not have the icon.
    let icons = Path::new(UI).join("icons");
    fs::create_dir_all(out.join("icons")).expect("cannot make the output folder");
    let mut names: Vec<_> = fs::read_dir(&icons)
        .expect("cannot read the icons folder")
        .map(|e| e.expect("cannot read the icons folder").file_name())
        .collect();
    names.sort();
    for name in names {
        fs::copy(icons.join(&name), out.join("icons").join(&name)).expect("cannot copy an icon");
        let name = name.to_str().expect("an icon name is not UTF-8");
        xml += &format!("    <file alias=\"icons/scalable/actions/{name}\">icons/{name}</file>\n");
    }
    // The dialog *About* shows the icon of the program, also when no package installed it.
    let icon = "io.github.wireless_cable.Vernicia.svg";
    let from = Path::new("../../packaging").join(icon);
    println!("cargo::rerun-if-changed={}", from.display());
    fs::copy(&from, out.join("icons").join(icon)).expect("cannot copy the icon of the program");
    xml += &format!("    <file alias=\"icons/scalable/apps/{icon}\">icons/{icon}</file>\n");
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
