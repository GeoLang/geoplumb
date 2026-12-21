#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
rm -rf items.gdb

python3 -I - <<'PY'
import json

from osgeo import gdal, ogr, osr
gdal.UseExceptions()
ogr.UseExceptions()


def check(result, what):
    # gdal answers these with a bool, which UseExceptions leaves unraised
    if not result:
        raise SystemExit(f"gdal did not {what}: {gdal.GetLastErrorMsg()}")


dataset = ogr.GetDriverByName("OpenFileGDB").CreateDataSource("items.gdb")
utm = osr.SpatialReference()
utm.ImportFromEPSG(32632)

domains = [
    ogr.CreateCodedFieldDomain("class_codes", "land use class", ogr.OFTInteger, ogr.OFSTNone,
                               {"1": "Residential", "2": "Commercial", "3": None}),
    ogr.CreateCodedFieldDomain("zone_codes", "", ogr.OFTString, ogr.OFSTNone,
                               {"A": "Agricultural", "B": "Business", "C": ""}),
    ogr.CreateCodedFieldDomain("small_codes", "small integers", ogr.OFTInteger, ogr.OFSTInt16,
                               {"-1": "Unknown", "0": "None"}),
    ogr.CreateRangeFieldDomain("height_range", "height in metres", ogr.OFTInteger, ogr.OFSTNone,
                               0, True, 500, True),
    ogr.CreateRangeFieldDomain("ratio_range", "", ogr.OFTReal, ogr.OFSTNone, 0.125, True, 1.5, True),
    ogr.CreateRangeFieldDomain("float_range", "single precision", ogr.OFTReal, ogr.OFSTFloat32,
                               -2.5, True, 2.5, True),
    ogr.CreateRangeFieldDomainDateTime("survey_window", "survey dates", "2000-01-01T00:00:00", True,
                                       "2030-12-31T23:59:59", True),
]
domains[1].SetSplitPolicy(ogr.OFDSP_DUPLICATE)
domains[1].SetMergePolicy(ogr.OFDMP_SUM)
domains[4].SetSplitPolicy(ogr.OFDSP_GEOMETRY_RATIO)
domains[4].SetMergePolicy(ogr.OFDMP_GEOMETRY_WEIGHTED)
for domain in domains:
    check(dataset.AddFieldDomain(domain), f"add the domain {domain.GetName()}")

parcels = dataset.CreateLayer("parcels", utm, ogr.wkbPoint)
for name, kind, subtype, domain in [
    ("class", ogr.OFTInteger, ogr.OFSTNone, "class_codes"),
    ("zone", ogr.OFTString, ogr.OFSTNone, "zone_codes"),
    ("small", ogr.OFTInteger, ogr.OFSTInt16, "small_codes"),
    ("height", ogr.OFTInteger, ogr.OFSTNone, "height_range"),
    ("ratio", ogr.OFTReal, ogr.OFSTNone, "ratio_range"),
    ("surveyed", ogr.OFTDateTime, ogr.OFSTNone, "survey_window"),
    ("note", ogr.OFTString, ogr.OFSTNone, None),
]:
    definition = ogr.FieldDefn(name, kind)
    definition.SetSubType(subtype)
    if domain:
        definition.SetDomainName(domain)
    parcels.CreateField(definition)

deeds = dataset.CreateLayer("deeds", None, ogr.wkbNone)
deeds.CreateField(ogr.FieldDefn("parcel_id", ogr.OFTInteger))
owners = dataset.CreateLayer("owners", None, ogr.wkbNone)
owners.CreateField(ogr.FieldDefn("parcel_id", ogr.OFTInteger))
dataset.CreateLayer("surveys", None, ogr.wkbNone)
attachments = dataset.CreateLayer("parcels__ATTACH", None, ogr.wkbNone)
attachments.CreateField(ogr.FieldDefn("REL_OBJECTID", ogr.OFTInteger))
attachments.CreateField(ogr.FieldDefn("DATA", ogr.OFTBinary))
dataset = None

# gdal's OpenFileGDB refuses relationships on the geodatabase it is still creating
dataset = gdal.OpenEx("items.gdb", gdal.OF_VECTOR | gdal.OF_UPDATE)
deed = gdal.Relationship("parcel_deed", "parcels", "deeds", gdal.GRC_ONE_TO_ONE)
deed.SetLeftTableFields(["OBJECTID"])
deed.SetRightTableFields(["parcel_id"])
deed.SetForwardPathLabel("has deed")
deed.SetBackwardPathLabel("deed of")
owned = gdal.Relationship("parcel_owners", "parcels", "owners", gdal.GRC_ONE_TO_MANY)
owned.SetLeftTableFields(["OBJECTID"])
owned.SetRightTableFields(["parcel_id"])
owned.SetType(gdal.GRT_COMPOSITE)
owned.SetForwardPathLabel("owned by")
surveyed = gdal.Relationship("parcel_surveys", "parcels", "surveys", gdal.GRC_MANY_TO_MANY)
surveyed.SetLeftTableFields(["OBJECTID"])
surveyed.SetRightTableFields(["OBJECTID"])
surveyed.SetBackwardPathLabel("surveyed parcels")
attached = gdal.Relationship("parcel_attachments", "parcels", "parcels__ATTACH", gdal.GRC_ONE_TO_MANY)
attached.SetLeftTableFields(["OBJECTID"])
attached.SetRightTableFields(["REL_OBJECTID"])
attached.SetRelatedTableType("media")
for relationship in [deed, owned, surveyed, attached]:
    check(dataset.AddRelationship(relationship), f"add the relationship {relationship.GetName()}")
dataset = None

# gdal's writer never produces these items: a root without a prefix, a fractional second with a zone,
# and definitions gdal fails to parse and leaves out
NAMESPACES = ('xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" '
              'xmlns:typens="http://www.esri.com/schemas/ArcGIS/10.1"')
RANGE_DOMAIN_TYPE = "{C29DA988-8C3E-45F7-8B5C-18E51EE7BEB4}"
RELATIONSHIP_TYPE = "{B606A7E1-FA5B-439C-849C-6E9C2481537B}"
HAND_WRITTEN_ITEMS = [
    ("esri_window", RANGE_DOMAIN_TYPE,
     f'<GPRangeDomain2 xsi:type="typens:GPRangeDomain2" {NAMESPACES}><DomainName>esri_window</DomainName>'
     '<FieldType>esriFieldTypeDate</FieldType><MergePolicy>ESRIMPTSUMVALUES</MergePolicy>'
     '<SplitPolicy>esriSPTUnknownPolicy</SplitPolicy><Description>  written by esri</Description>'
     '<MaxValue xsi:type="xs:dateTime">2021-06-30T18:45:00+02:00</MaxValue>'
     '<MinValue xsi:type="xs:dateTime">2020-02-29T08:30:15.6Z</MinValue></GPRangeDomain2>'),
    ("text_range", RANGE_DOMAIN_TYPE,
     f'<typens:GPRangeDomain2 xsi:type="typens:GPRangeDomain2" {NAMESPACES}><DomainName>text_range</DomainName>'
     '<FieldType>esriFieldTypeString</FieldType><MaxValue>z</MaxValue><MinValue>a</MinValue>'
     '</typens:GPRangeDomain2>'),
    ("bad_window", RANGE_DOMAIN_TYPE,
     f'<typens:GPRangeDomain2 xsi:type="typens:GPRangeDomain2" {NAMESPACES}><DomainName>bad_window</DomainName>'
     '<FieldType>esriFieldTypeDate</FieldType><MaxValue>2020-01-01</MaxValue><MinValue>soon</MinValue>'
     '</typens:GPRangeDomain2>'),
    ("deeds_owners", RELATIONSHIP_TYPE,
     f'<DERelationshipClassInfo xsi:type="typens:DERelationshipClassInfo" {NAMESPACES}><Name>deeds_owners</Name>'
     '<Cardinality>esriRelCardinalityManyToOne</Cardinality><OriginClassNames><Name>deeds</Name></OriginClassNames>'
     '<DestinationClassNames><Name>owners</Name></DestinationClassNames><OriginClassKeys/></DERelationshipClassInfo>'),
]
dataset = gdal.OpenEx("items.gdb", gdal.OF_VECTOR | gdal.OF_UPDATE, open_options=["LIST_ALL_TABLES=YES"])
items = dataset.GetLayerByName("GDB_Items")
for name, type_uuid, definition in HAND_WRITTEN_ITEMS:
    item = ogr.Feature(items.GetLayerDefn())
    item.SetField("Name", name)
    item.SetField("Type", type_uuid)
    item.SetField("Definition", definition)
    items.CreateFeature(item)
dataset = None

SPLIT_POLICIES = {ogr.OFDSP_DEFAULT_VALUE: "default value", ogr.OFDSP_DUPLICATE: "duplicate",
                  ogr.OFDSP_GEOMETRY_RATIO: "geometry ratio"}
MERGE_POLICIES = {ogr.OFDMP_DEFAULT_VALUE: "default value", ogr.OFDMP_SUM: "sum",
                  ogr.OFDMP_GEOMETRY_WEIGHTED: "geometry weighted"}
CARDINALITIES = {gdal.GRC_ONE_TO_ONE: "one to one", gdal.GRC_ONE_TO_MANY: "one to many",
                 gdal.GRC_MANY_TO_ONE: "many to one", gdal.GRC_MANY_TO_MANY: "many to many"}
RELATIONSHIP_TYPES = {gdal.GRT_ASSOCIATION: "association", gdal.GRT_COMPOSITE: "composite",
                      gdal.GRT_AGGREGATION: "aggregation"}


def read_domain(domain):
    read = {
        "name": domain.GetName(),
        "description": domain.GetDescription(),
        "field_type": ogr.GetFieldTypeName(domain.GetFieldType()),
        "field_subtype": ogr.GetFieldSubTypeName(domain.GetFieldSubType()),
        "split_policy": SPLIT_POLICIES[domain.GetSplitPolicy()],
        "merge_policy": MERGE_POLICIES[domain.GetMergePolicy()],
    }
    if domain.GetDomainType() == ogr.OFDT_CODED:
        read["coded_values"] = [[code, label] for code, label in domain.GetEnumeration().items()]
        return read
    if not (domain.IsMinInclusive() and domain.IsMaxInclusive()):
        raise SystemExit(f"gdal read the domain {domain.GetName()} with an exclusive bound")
    read["minimum"] = domain.GetMinAsString()
    read["maximum"] = domain.GetMaxAsString()
    return read


def read_relationship(relationship):
    # gdal's python bindings give None for an empty field list
    return {
        "name": relationship.GetName(),
        "left_table_name": relationship.GetLeftTableName(),
        "right_table_name": relationship.GetRightTableName(),
        "mapping_table_name": relationship.GetMappingTableName(),
        "left_table_fields": relationship.GetLeftTableFields() or [],
        "right_table_fields": relationship.GetRightTableFields() or [],
        "left_mapping_table_fields": relationship.GetLeftMappingTableFields() or [],
        "right_mapping_table_fields": relationship.GetRightMappingTableFields() or [],
        "cardinality": CARDINALITIES[relationship.GetCardinality()],
        "relationship_type": RELATIONSHIP_TYPES[relationship.GetType()],
        "related_table_type": relationship.GetRelatedTableType(),
        "forward_path_label": relationship.GetForwardPathLabel(),
        "backward_path_label": relationship.GetBackwardPathLabel(),
    }


dataset = gdal.OpenEx("items.gdb", gdal.OF_VECTOR)
parcels = dataset.GetLayerByName("parcels").GetLayerDefn()
expected = {
    "domains": [read_domain(dataset.GetFieldDomain(name)) for name in dataset.GetFieldDomainNames()],
    "relationships": [read_relationship(dataset.GetRelationship(name)) for name in dataset.GetRelationshipNames()],
    "parcels_field_domains": {parcels.GetFieldDefn(index).GetName(): parcels.GetFieldDefn(index).GetDomainName()
                              for index in range(parcels.GetFieldCount())},
}
dataset = gdal.OpenEx("items.gdb", gdal.OF_VECTOR, open_options=["LIST_ALL_TABLES=YES"])
expected["item_uuids"] = [[item.GetField("Name"), item.GetField("UUID")]
                          for item in dataset.GetLayerByName("GDB_Items")]
with open("items_expected.json", "w") as written:
    json.dump(expected, written, indent=1)
    written.write("\n")
PY
