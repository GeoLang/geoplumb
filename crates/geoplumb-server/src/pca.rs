use geoplumb::Bbox;
use geoplumb::pca::{PrincipalComponentAnalysis, PrincipalComponents, principal_components};

use crate::training::{Trained, TrainingChain};

fn variance_report(analysis: &PrincipalComponentAnalysis) -> String {
    let total: f64 = analysis.eigenvalues.iter().sum();
    let per_component: Vec<String> = analysis
        .eigenvalues
        .iter()
        .enumerate()
        .map(|(index, eigenvalue)| {
            format!(
                "component {} eigenvalue {eigenvalue} {:.2}%",
                index + 1,
                100.0 * eigenvalue / total
            )
        })
        .collect();
    format!(
        "pca variance over {} pixels: {}",
        analysis.pixels,
        per_component.join(", ")
    )
}

pub(crate) fn train_pca(
    chain: &TrainingChain,
    region: Bbox,
    components: usize,
) -> Result<Trained<PrincipalComponents>, String> {
    chain.read_or_train(
        "pca",
        format_args!("{region:?} {components}"),
        async |engine, node| {
            let analysis = principal_components(engine, node, region, components).await?;
            Ok(Trained {
                report: variance_report(&analysis),
                element: analysis.components,
            })
        },
    )
}
