use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use geoplumb::elements::{DomainKind, FieldDomain, Geodatabase, RangeBound, Relationship};
use serde_json::Value;

fn fixture_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/filegdb_fixture")
}

fn geodatabase() -> Geodatabase {
    Geodatabase::open(&fixture_directory().join("items.gdb")).unwrap()
}

fn gdal_read_back() -> Value {
    let text = std::fs::read_to_string(fixture_directory().join("items_expected.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn texts(value: &Value) -> Vec<&str> {
    value.as_array().unwrap().iter().map(text).collect()
}

fn bound_matches(bound: &RangeBound, gdal_text: &str) -> bool {
    match bound {
        RangeBound::Integer(number) => number.to_string() == gdal_text,
        RangeBound::Real(number) => *number == gdal_text.parse::<f64>().unwrap(),
        RangeBound::DateTime(date_time) => date_time.to_string() == gdal_text,
    }
}

fn assert_domain(domain: &FieldDomain, expected: &Value) {
    let name = &domain.name;
    assert_eq!(name, text(&expected["name"]));
    assert_eq!(domain.description, text(&expected["description"]), "{name}");
    assert_eq!(
        domain.field_type.ogr_type(),
        text(&expected["field_type"]),
        "{name}"
    );
    assert_eq!(
        domain.field_type.ogr_subtype(),
        text(&expected["field_subtype"]),
        "{name}"
    );
    assert_eq!(
        domain.split_policy.to_string(),
        text(&expected["split_policy"]),
        "{name}"
    );
    assert_eq!(
        domain.merge_policy.to_string(),
        text(&expected["merge_policy"]),
        "{name}"
    );
    match &domain.kind {
        DomainKind::Coded(values) => {
            let read: Vec<[&str; 2]> = values
                .iter()
                .map(|value| [value.code.as_str(), value.label.as_str()])
                .collect();
            let gdal: Vec<[&str; 2]> = expected["coded_values"]
                .as_array()
                .unwrap_or_else(|| panic!("gdal reads {name} as a range domain"))
                .iter()
                .map(|pair| [text(&pair[0]), text(&pair[1])])
                .collect();
            assert_eq!(read, gdal, "{name}");
        }
        DomainKind::Range { minimum, maximum } => {
            let gdal_minimum = expected["minimum"]
                .as_str()
                .unwrap_or_else(|| panic!("gdal reads {name} as a coded domain"));
            assert!(
                bound_matches(minimum, gdal_minimum),
                "{name}: {minimum:?} against {gdal_minimum}"
            );
            let gdal_maximum = text(&expected["maximum"]);
            assert!(
                bound_matches(maximum, gdal_maximum),
                "{name}: {maximum:?} against {gdal_maximum}"
            );
        }
    }
}

#[test]
fn domains_match_gdal() {
    let domains = geodatabase().domains();
    let gdal = gdal_read_back();
    let gdal_domains = gdal["domains"].as_array().unwrap();
    let names: Vec<&str> = domains.iter().map(|domain| domain.name.as_str()).collect();
    let gdal_names: Vec<&str> = gdal_domains
        .iter()
        .map(|domain| text(&domain["name"]))
        .collect();
    assert_eq!(names, gdal_names);
    for (domain, expected) in domains.iter().zip(gdal_domains) {
        assert_domain(domain, expected);
    }
}

fn assert_relationship(relationship: &Relationship, expected: &Value) {
    let name = &relationship.name;
    assert_eq!(name, text(&expected["name"]));
    assert_eq!(
        relationship.left_table_name,
        text(&expected["left_table_name"]),
        "{name}"
    );
    assert_eq!(
        relationship.right_table_name,
        text(&expected["right_table_name"]),
        "{name}"
    );
    assert_eq!(
        relationship.mapping_table_name.as_deref().unwrap_or(""),
        text(&expected["mapping_table_name"]),
        "{name}"
    );
    assert_eq!(
        relationship.left_table_fields,
        texts(&expected["left_table_fields"]),
        "{name}"
    );
    assert_eq!(
        relationship.right_table_fields,
        texts(&expected["right_table_fields"]),
        "{name}"
    );
    assert_eq!(
        relationship.left_mapping_table_fields,
        texts(&expected["left_mapping_table_fields"]),
        "{name}"
    );
    assert_eq!(
        relationship.right_mapping_table_fields,
        texts(&expected["right_mapping_table_fields"]),
        "{name}"
    );
    assert_eq!(
        relationship.cardinality.to_string(),
        text(&expected["cardinality"]),
        "{name}"
    );
    assert_eq!(
        relationship.relationship_type.to_string(),
        text(&expected["relationship_type"]),
        "{name}"
    );
    assert_eq!(
        relationship.related_table_type.to_string(),
        text(&expected["related_table_type"]),
        "{name}"
    );
    assert_eq!(
        relationship.forward_path_label,
        text(&expected["forward_path_label"]),
        "{name}"
    );
    assert_eq!(
        relationship.backward_path_label,
        text(&expected["backward_path_label"]),
        "{name}"
    );
}

#[test]
fn item_uuids_match_gdal() {
    let geodatabase = geodatabase();
    let read: Vec<[&str; 2]> = geodatabase
        .items()
        .iter()
        .map(|item| [item.name.as_str(), item.uuid.as_str()])
        .collect();
    let expected = gdal_read_back();
    let gdal: Vec<[&str; 2]> = expected["item_uuids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| [text(&pair[0]), text(&pair[1])])
        .collect();
    assert_eq!(read, gdal);
}

#[test]
fn relationships_match_gdal() {
    let relationships = geodatabase().relationships();
    let gdal = gdal_read_back();
    let gdal_relationships = gdal["relationships"].as_array().unwrap();
    let names: Vec<&str> = relationships
        .iter()
        .map(|relationship| relationship.name.as_str())
        .collect();
    let gdal_names: Vec<&str> = gdal_relationships
        .iter()
        .map(|relationship| text(&relationship["name"]))
        .collect();
    assert_eq!(names, gdal_names);
    for (relationship, expected) in relationships.iter().zip(gdal_relationships) {
        assert_relationship(relationship, expected);
    }
}

#[test]
fn fields_name_the_domain_gdal_binds_them_to() {
    let parcels = geodatabase().table("parcels").unwrap();
    let gdal = gdal_read_back();
    let gdal_bindings = gdal["parcels_field_domains"].as_object().unwrap();
    let bindings: BTreeMap<&str, &str> = parcels
        .fields
        .iter()
        .map(|field| (field.name.as_str(), field.domain.as_deref().unwrap_or("")))
        .collect();
    let gdal_bindings: BTreeMap<&str, &str> = gdal_bindings
        .iter()
        .map(|(field, domain)| (field.as_str(), text(domain)))
        .collect();
    assert_eq!(bindings, gdal_bindings);
}
