use std::env;
use std::path::PathBuf;

fn main() {
	let va = pkg_config::probe_library("libva").expect("libva development files are required");
	let mut bindings = bindgen::Builder::default()
		.header_contents("vaapi.h", "#include <va/va.h>\n#include <va/va_vpp.h>")
		.allowlist_type("VAProcPipelineParameterBuffer|VAProcPipelineCaps|VARectangle")
		.allowlist_var("VA_(STATUS_SUCCESS|INVALID_ID|PROGRESSIVE|ROTATION_.*|MIRROR_.*|SOURCE_RANGE_FULL)")
		.allowlist_function("va(CreateConfig|DestroyConfig|CreateContext|DestroyContext|QueryVideoProcPipelineCaps|CreateBuffer|DestroyBuffer|BeginPicture|RenderPicture|EndPicture|SyncSurface|ErrorStr)")
		.prepend_enum_name(false)
		.layout_tests(false);
	for path in va.include_paths {
		bindings = bindings.clang_arg(format!("-I{}", path.display()));
	}
	let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
	bindings
		.generate()
		.expect("generate libva bindings")
		.write_to_file(output.join("vaapi.rs"))
		.expect("write libva bindings");
}
