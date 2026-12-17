use std::collections::HashMap;
use std::f64::consts::PI;

use super::blocks::{InsertMode, Translator, block_key};
use super::curves::line_through;
use super::dimension_style::DimensionStyle;
use super::feature::{Drawn, DxfFeature, Placement};
use super::geometry::{
    ObjectAxes, Shape, Vertex, WORLD_Z, close_ring, minus, plan_distance, plus, scaled,
};
use super::groups::Entity;
use super::text::plain_mtext;

struct Arrow {
    features: Vec<DxfFeature>,
    line_start: Vertex,
}

// autocad runs a leader up to its end under these arrows and shortens it by the arrow's length under the others
const ARROWS_WITHOUT_LENGTH: [&str; 6] = [
    "_ARCHTICK",
    "_DOTSMALL",
    "_INTEGRAL",
    "_NONE",
    "_OBLIQUE",
    "_SMALL",
];

fn arrow_at(
    translator: &mut Translator,
    owner: &DxfFeature,
    block_handle: &[u8],
    [tip, next]: [Vertex; 2],
    size: f64,
) -> Result<Arrow, String> {
    let segment = plan_distance(tip, next);
    // autocad draws no arrow longer than half its line
    if size == 0.0 || segment == 0.0 || size > 0.5 * segment {
        return Ok(Arrow {
            features: Vec::new(),
            line_start: tip,
        });
    }
    let along = scaled([next[0] - tip[0], next[1] - tip[1], 0.0], size / segment);
    let arrow_owner = DxfFeature {
        extrusion: WORLD_Z,
        ..owner.clone()
    };
    let block = translator
        .definitions
        .block_keys_by_handle
        .get(block_handle)
        .cloned();
    let has_length = block
        .as_deref()
        .is_none_or(|key| !ARROWS_WITHOUT_LENGTH.contains(&key));
    let features = match block {
        None => {
            let side = [along[1] / 6.0, -along[0] / 6.0, 0.0];
            let base = plus(tip, along);
            let mut ring = vec![plus(base, side), tip, minus(base, side)];
            close_ring(&mut ring);
            vec![DxfFeature {
                drawn: Drawn::Fill,
                ..arrow_owner.with_shape(Shape::Polygon(vec![ring]))
            }]
        }
        Some(key) => {
            // arrow blocks point right and are one unit long
            let placement = Placement {
                insertion_point: tip,
                scale: [size; 3],
                rotation: along[1].atan2(along[0]) + PI,
            };
            translator.insert_block(&key, placement, arrow_owner, InsertMode::SeparateFeatures)?
        }
    };
    Ok(Arrow {
        features,
        line_start: if has_length { plus(tip, along) } else { tip },
    })
}

fn dimension_style(translator: &Translator, entity: &Entity) -> Result<DimensionStyle, String> {
    let mut style = entity
        .groups
        .iter()
        .rfind(|group| group.code == 3)
        .and_then(|name| translator.definitions.dimension_styles.get(&*name.value))
        .cloned()
        .unwrap_or_default();
    style.apply_overrides(entity)?;
    Ok(style)
}

pub(super) fn translate_dimension(
    translator: &mut Translator,
    entity: &Entity,
) -> Result<Vec<DxfFeature>, String> {
    let mut block = None;
    let mut text = String::new();
    let mut arrow_point = [0.0; 3];
    let mut text_point = [0.0; 3];
    let mut clone_offset = [0.0; 3];
    let mut first_target = [0.0; 3];
    let mut second_target = [0.0; 3];
    for group in &entity.groups {
        match group.code {
            1 => text = translator.decode(group)?,
            2 => block = Some(block_key(&group.value)),
            10 | 20 | 30 => group.set_axis(&mut arrow_point)?,
            11 | 21 | 31 => group.set_axis(&mut text_point)?,
            12 | 22 | 32 => group.set_axis(&mut clone_offset)?,
            13 | 23 | 33 => group.set_axis(&mut second_target)?,
            14 | 24 | 34 => group.set_axis(&mut first_target)?,
            _ => {}
        }
    }
    let feature = translator.feature(entity)?;
    if let Some(key) = block
        && let Some(content) = translator.content(&key)?
        && !content.features.is_empty()
    {
        let placement = Placement {
            insertion_point: clone_offset,
            ..Placement::default()
        };
        return translator.insert_block(&key, placement, feature, InsertMode::SeparateFeatures);
    }
    let style = dimension_style(translator, entity)?;
    let flat = |point: Vertex| [point[0], point[1], 0.0];
    drawn_dimension(
        translator,
        feature,
        &style,
        &DimensionPoints {
            arrow: flat(arrow_point),
            text: flat(text_point),
            first_target: flat(first_target),
            second_target: flat(second_target),
        },
        &text,
    )
}

struct DimensionPoints {
    arrow: Vertex,
    text: Vertex,
    first_target: Vertex,
    second_target: Vertex,
}

fn drawn_dimension(
    translator: &mut Translator,
    feature: DxfFeature,
    style: &DimensionStyle,
    points: &DimensionPoints,
    text: &str,
) -> Result<Vec<DxfFeature>, String> {
    // gdal's fallback for a DIMENSION without a block, which draws every kind as a linear one
    let first_arrow = points.arrow;
    let reach = plan_distance(points.first_target, first_arrow);
    let across = match reach > 0.0 {
        true => scaled(minus(first_arrow, points.first_target), 1.0 / reach),
        false => [0.0; 3],
    };
    let second_arrow = if reach > 0.0 {
        // the foot of the second target on the line through the first arrow at a right angle to its extension line
        let to_arrow = minus(first_arrow, points.second_target);
        let height = to_arrow[0] * across[0] + to_arrow[1] * across[1];
        plus(points.second_target, scaled(across, height))
    } else {
        points.second_target
    };
    let arrow_size = style.arrow_size * style.scale;
    let first = arrow_at(
        translator,
        &feature,
        b"",
        [first_arrow, second_arrow],
        arrow_size,
    )?;
    let second = arrow_at(
        translator,
        &feature,
        b"",
        [second_arrow, first.line_start],
        arrow_size,
    )?;
    let mut lines = vec![vec![first_arrow, second_arrow]];
    for (is_hidden, target, arrow) in [
        (
            style.hides_first_extension,
            points.first_target,
            first_arrow,
        ),
        (
            style.hides_second_extension,
            points.second_target,
            second_arrow,
        ),
    ] {
        let start = plus(target, scaled(across, style.extension_offset));
        let end = plus(arrow, scaled(across, style.extension_overshoot));
        if !is_hidden && plan_distance(start, end) > 0.0 {
            lines.push(vec![start, end]);
        }
    }
    let label = (text != " ").then(|| {
        let measured = format!(
            "{:.*}",
            style.decimals,
            plan_distance(first_arrow, second_arrow)
        );
        let text = if text.is_empty() { "<>" } else { text };
        DxfFeature {
            drawn: Drawn::Text,
            text: Some(plain_mtext(&text.replacen("<>", &measured, 1))),
            ..feature.clone().with_shape(Shape::Point(points.text))
        }
    });
    let mut features = vec![feature.with_shape(Shape::MultiLine(lines))];
    features.extend(first.features);
    features.extend(second.features);
    features.extend(label);
    Ok(features)
}

pub(super) fn translate_leader(
    translator: &mut Translator,
    entity: &Entity,
) -> Result<Vec<DxfFeature>, String> {
    let mut line: Vec<Vertex> = Vec::new();
    let mut has_arrow = true;
    let mut is_spline = false;
    let mut has_text = false;
    let mut is_flipped = true;
    let mut text_width = 0.0;
    let mut direction = [1.0, 0.0, 0.0];
    for group in &entity.groups {
        match group.code {
            10 => line.push([group.real()?, 0.0, 0.0]),
            20 | 30 => group.set_axis(
                line.last_mut()
                    .ok_or_else(|| group.error("comes before the first vertex"))?,
            )?,
            41 => text_width = group.real()?,
            71 => has_arrow = group.integer()? != 0,
            72 => is_spline = group.integer()? != 0,
            73 => has_text = group.integer()? == 0,
            74 => is_flipped = group.integer()? != 0,
            211 | 221 | 231 => group.set_axis(&mut direction)?,
            _ => {}
        }
    }
    let style = dimension_style(translator, entity)?;
    let feature = translator.feature(entity)?;
    // a scale of 0 stands for the scale of the viewport
    let scale = if style.scale == 0.0 { 1.0 } else { style.scale };
    let mut arrow_features = Vec::new();
    if has_arrow && let [tip, next, ..] = line[..] {
        let arrow = arrow_at(
            translator,
            &feature,
            &style.leader_arrow_handle,
            [tip, next],
            style.arrow_size * scale,
        )?;
        line[0] = arrow.line_start;
        arrow_features = arrow.features;
    }
    if is_flipped {
        direction = scaled(direction, -1.0);
    }
    if is_spline {
        line = line_through(&line, has_text.then_some(direction));
    }
    // autocad runs the line on under the text without storing a vertex for it
    if style.text_above_line
        && has_text
        && let [_, .., end] = line[..]
    {
        let reach = style.text_gap * scale + text_width;
        line.push(plus(end, scaled(direction, reach)));
    }
    let mut features = vec![feature.with_shape(Shape::Line(line))];
    features.extend(arrow_features);
    Ok(features)
}

#[derive(Default)]
struct LeaderVertex {
    at: Vertex,
    breaks: Vec<[Vertex; 2]>,
}

#[derive(Default)]
struct MultileaderBranch {
    landing: Vertex,
    dogleg_direction: Vertex,
    dogleg_length: f64,
    dogleg_breaks: Vec<[Vertex; 2]>,
    lines: Vec<Vec<LeaderVertex>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Invisible,
    Straight,
    Spline,
}

struct Multileader {
    branches: Vec<MultileaderBranch>,
    line_kind: LineKind,
    has_dogleg: bool,
    scale: f64,
    arrow_handle: Vec<u8>,
    arrow_size: f64,
    text: String,
    text_point: Vertex,
    block_handle: Vec<u8>,
    block_placement: Placement,
    attribute_texts: HashMap<String, String>,
}

impl Multileader {
    fn read(translator: &Translator, entity: &Entity) -> Result<Multileader, String> {
        enum Section {
            Common,
            Context,
            Branch,
            Line,
        }
        let mut leader = Multileader {
            branches: Vec::new(),
            line_kind: LineKind::Straight,
            has_dogleg: true,
            scale: 1.0,
            arrow_handle: Vec::new(),
            arrow_size: 4.0,
            text: String::new(),
            text_point: [0.0; 3],
            block_handle: Vec::new(),
            block_placement: Placement::default(),
            attribute_texts: HashMap::new(),
        };
        let mut section = Section::Common;
        let mut branch = MultileaderBranch::default();
        let mut line: Vec<LeaderVertex> = Vec::new();
        let mut broken_vertex = 0;
        let mut cut = [[0.0; 3]; 2];
        let mut attribute_handle = None;
        for group in &entity.groups {
            match (&section, group.code) {
                (Section::Common, 300) => section = Section::Context,
                (Section::Common, 342) => leader.arrow_handle = group.value.to_vec(),
                (Section::Common, 42) => leader.arrow_size = group.real()?,
                (Section::Common, 330) => attribute_handle = Some(translator.decode(group)?),
                (Section::Common, 302) => {
                    if let Some(handle) = attribute_handle.take() {
                        let text = plain_mtext(&translator.decode(group)?);
                        leader.attribute_texts.insert(handle, text);
                    }
                }
                (Section::Common, 170) => {
                    leader.line_kind = match group.integer()? {
                        0 => LineKind::Invisible,
                        2 => LineKind::Spline,
                        _ => LineKind::Straight,
                    }
                }
                (Section::Common, 291) => leader.has_dogleg = group.integer()? != 0,

                (Section::Context, 301) => section = Section::Common,
                (Section::Context, 302) => section = Section::Branch,
                (Section::Context, 304) => leader.text = plain_mtext(&translator.decode(group)?),
                (Section::Context, 40) => leader.scale = group.real()?,
                (Section::Context, 12 | 22) => group.set_axis(&mut leader.text_point)?,
                (Section::Context, 341) => leader.block_handle = group.value.to_vec(),
                (Section::Context, 15 | 25) => {
                    group.set_axis(&mut leader.block_placement.insertion_point)?;
                }
                (Section::Context, 16 | 26) => {
                    group.set_axis(&mut leader.block_placement.scale)?;
                }
                (Section::Context, 46) => leader.block_placement.rotation = group.real()?,

                (Section::Branch, 303) => {
                    section = Section::Context;
                    leader.branches.push(std::mem::take(&mut branch));
                }
                (Section::Branch, 304) => section = Section::Line,
                (Section::Branch, 10 | 20) => group.set_axis(&mut branch.landing)?,
                (Section::Branch, 11 | 21) => group.set_axis(&mut branch.dogleg_direction)?,
                (Section::Branch, 12 | 22) => group.set_axis(&mut cut[0])?,
                (Section::Branch, 13) => group.set_axis(&mut cut[1])?,
                (Section::Branch, 23) => {
                    group.set_axis(&mut cut[1])?;
                    branch.dogleg_breaks.push(cut);
                }
                (Section::Branch, 40) => branch.dogleg_length = group.real()?,

                (Section::Line, 305) => {
                    section = Section::Branch;
                    branch.lines.push(std::mem::take(&mut line));
                }
                (Section::Line, 10) => line.push(LeaderVertex {
                    at: [group.real()?, 0.0, 0.0],
                    breaks: Vec::new(),
                }),
                (Section::Line, 20) => {
                    let vertex = line
                        .last_mut()
                        .ok_or_else(|| group.error("comes before the first vertex"))?;
                    group.set_axis(&mut vertex.at)?;
                }
                (Section::Line, 90) => broken_vertex = group.count()?,
                (Section::Line, 11 | 21) => group.set_axis(&mut cut[0])?,
                (Section::Line, 12) => group.set_axis(&mut cut[1])?,
                (Section::Line, 22) => {
                    group.set_axis(&mut cut[1])?;
                    line.get_mut(broken_vertex)
                        .ok_or_else(|| group.error("breaks a vertex the leader line lacks"))?
                        .breaks
                        .push(cut);
                }
                _ => {}
            }
        }
        Ok(leader)
    }

    fn draw(
        &self,
        translator: &mut Translator,
        owner: &DxfFeature,
    ) -> Result<Vec<DxfFeature>, String> {
        let mut lines = Vec::new();
        let mut arrow_features = Vec::new();
        let branches = match self.line_kind {
            LineKind::Invisible => &[],
            _ => self.branches.as_slice(),
        };
        let content_block = translator
            .definitions
            .block_keys_by_handle
            .get(&self.block_handle)
            .cloned();
        for branch in branches {
            let has_dogleg = self.has_dogleg && self.line_kind != LineKind::Spline;
            let dogleg_end = plus(
                branch.landing,
                scaled(branch.dogleg_direction, branch.dogleg_length),
            );
            // the file keeps the dogleg of a leader that does not draw it
            let landing = if has_dogleg {
                branch.landing
            } else {
                dogleg_end
            };
            for vertices in branch.lines.iter().filter(|line| !line.is_empty()) {
                let next = vertices.get(1).map_or(landing, |vertex| vertex.at);
                let arrow = arrow_at(
                    translator,
                    owner,
                    &self.arrow_handle,
                    [vertices[0].at, next],
                    self.arrow_size * self.scale,
                )?;
                arrow_features.extend(arrow.features);
                let mut line = vec![arrow.line_start];
                for (index, vertex) in vertices.iter().enumerate() {
                    if index > 0 {
                        line.push(vertex.at);
                    }
                    if self.line_kind == LineKind::Straight {
                        break_line(&mut line, &vertex.breaks, &mut lines);
                    }
                }
                line.push(landing);
                if self.line_kind == LineKind::Spline {
                    let toward_text =
                        content_block.is_none() && branch.dogleg_direction != [0.0; 3];
                    line = line_through(&line, toward_text.then_some(branch.dogleg_direction));
                }
                lines.push(line);
            }
            if has_dogleg && plan_distance(landing, dogleg_end) > 0.0 {
                let mut dogleg = vec![landing];
                break_line(&mut dogleg, &branch.dogleg_breaks, &mut lines);
                dogleg.push(dogleg_end);
                lines.push(dogleg);
            }
        }
        let mut features = vec![owner.clone().with_shape(Shape::MultiLine(lines))];
        features.extend(arrow_features);
        if let Some(key) = content_block {
            features.extend(self.block_content(translator, owner, &key)?);
        }
        if !self.text.is_empty() && self.text != " " {
            features.push(DxfFeature {
                drawn: Drawn::Text,
                text: Some(self.text.clone()),
                ..owner.clone().with_shape(Shape::Point(self.text_point))
            });
        }
        Ok(features)
    }

    fn block_content(
        &self,
        translator: &mut Translator,
        owner: &DxfFeature,
        key: &str,
    ) -> Result<Vec<DxfFeature>, String> {
        let owner = DxfFeature {
            extrusion: WORLD_Z,
            ..owner.clone()
        };
        let mut placement = self.block_placement;
        placement.scale[0] *= self.scale;
        placement.scale[1] *= self.scale;
        let mut features =
            translator.insert_block(key, placement, owner.clone(), InsertMode::MergedShapes)?;
        let Some(content) = translator.content(key)? else {
            return Ok(features);
        };
        let axes = ObjectAxes::from_extrusion(WORLD_Z);
        for definition in content.features.iter() {
            let text = definition
                .entity_handle
                .as_ref()
                .and_then(|handle| self.attribute_texts.get(handle));
            let Some(text) = text else { continue };
            let mut attribute = DxfFeature {
                text: Some(text.clone()),
                is_attribute_definition: false,
                ..definition.clone()
            };
            if let Some(shape) = &mut attribute.shape {
                placement.place(&axes, content.base_point, shape);
            }
            attribute.inherit_from(&owner);
            features.push(attribute);
        }
        Ok(features)
    }
}

fn break_line(line: &mut Vec<Vertex>, breaks: &[[Vertex; 2]], lines: &mut Vec<Vec<Vertex>>) {
    for [end, start] in breaks {
        line.push(*end);
        lines.push(std::mem::replace(line, vec![*start]));
    }
}

pub(super) fn translate_multileader(
    translator: &mut Translator,
    entity: &Entity,
) -> Result<Vec<DxfFeature>, String> {
    let leader = Multileader::read(translator, entity)?;
    let owner = translator.feature(entity)?;
    leader.draw(translator, &owner)
}
