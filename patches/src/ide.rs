use r#override::{Source, Sources, item, root};

use std::error::Error;

pub(super) fn patch(sources: &mut Sources) -> Result<(), Box<dyn Error>> {
    sources.edit("src/lib.rs", patch_ide_source)?;
    sources.edit("src/view_crate_graph.rs", patch_view_crate_graph_source)?;
    sources.edit(
        "src/syntax_highlighting/tests.rs",
        patch_syntax_highlighting_benches,
    )?;
    Ok(())
}

fn patch_ide_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(root())?
        .mount_module("mod visibility", "visibility.rs")?;
    source
        .select(item("Analysis"))?
        .add_field("guard: Option<crate::visibility::AnalysisGuard>")?;
    source
        .select(item("AnalysisHost::analysis").record("Analysis"))?
        .add_field("guard: None")?;
    source
        .select(item("Analysis::from_ra_fixture_with_on_cursor").record("Analysis"))?
        .add_field("guard: None")?;
    source
        .select(item("AnalysisHost::trigger_garbage_collection").call("hir::collect_ty_garbage"))?
        .set_value("self.db.request_garbage_collection()")?;

    Ok(())
}

fn patch_view_crate_graph_source(source: &mut Source) -> Result<(), Box<dyn Error>> {
    source
        .select(root().import("all_crates"))?
        .redirect("crate::visibility::all_crates")?;
    Ok(())
}

// These benchmarks load bench_data from the upstream repository.
fn patch_syntax_highlighting_benches(source: &mut Source) -> Result<(), Box<dyn Error>> {
    for benchmark in [
        "benchmark_syntax_highlighting_long_struct",
        "syntax_highlighting_not_quadratic",
        "benchmark_syntax_highlighting_parser",
    ] {
        source
            .select(item(benchmark))?
            .add_attribute("#[ignore = \"bench_data not available in registry packages\"]")?;
    }
    Ok(())
}
