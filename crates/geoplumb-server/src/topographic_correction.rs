use geoplumb::Bbox;
use geoplumb::topographic_correction::{
    CoverFit, TopographicCorrection, TopographicFit, fit_topographic_correction,
};
use terrano_core::SunPosition;

use crate::training::{Trained, TrainingChain};

fn cover_report(cover: &CoverFit) -> String {
    let named = match cover.class {
        None => format!("over {} pixels", cover.pixels),
        Some(class) => format!("class {class} over {} pixels", cover.pixels),
    };
    if let Some(Err(reason)) = cover.bands.first()
        && cover
            .bands
            .iter()
            .all(|band| band.as_ref().err() == Some(reason))
    {
        return format!("{named}: every band is nodata on slopes, {reason}");
    }
    let per_band: Vec<String> = cover
        .bands
        .iter()
        .enumerate()
        .map(|(index, band)| match band {
            Ok(fit) => format!(
                "band {} c {} correlation with the sun's angle {:.3}",
                index + 1,
                fit.c,
                fit.correlation
            ),
            Err(reason) => format!("band {} is nodata on slopes, {reason}", index + 1),
        })
        .collect();
    format!("{named}: {}", per_band.join(", "))
}

fn fit_report(fit: &TopographicFit) -> String {
    let covers: Vec<String> = fit.covers.iter().map(cover_report).collect();
    format!("topographic_correction {}", covers.join("\n  "))
}

pub(crate) struct TopographicTraining {
    pub image_bands: u16,
    pub region: Bbox,
    pub sun: SunPosition,
}

pub(crate) fn train_topographic_correction(
    chain: &TrainingChain,
    training: &TopographicTraining,
) -> Result<Trained<TopographicCorrection>, String> {
    chain.read_or_train(
        "topographic_correction",
        format_args!("{:?}", training.region),
        async |engine, node| {
            let fit = fit_topographic_correction(
                engine,
                node,
                training.image_bands,
                training.region,
                training.sun,
            )
            .await?;
            Ok(Trained {
                report: fit_report(&fit),
                element: fit.correction,
            })
        },
    )
}
