<?xml version="1.0" encoding="UTF-8"?>
<wfs:FeatureCollection xmlns:wfs="http://www.opengis.net/wfs/2.0" xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:app="http://example.com/app" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" numberMatched="3" numberReturned="3">
  <wfs:boundedBy><gml:Envelope srsName="urn:ogc:def:crs:EPSG::4326" srsDimension="2"><gml:lowerCorner>46 7</gml:lowerCorner><gml:upperCorner>47 8</gml:upperCorner></gml:Envelope></wfs:boundedBy>
  <wfs:member>
    <app:parcel gml:id="parcel.1">
      <gml:boundedBy><gml:Envelope srsName="urn:ogc:def:crs:EPSG::4326"><gml:lowerCorner>46 7</gml:lowerCorner><gml:upperCorner>47 8</gml:upperCorner></gml:Envelope></gml:boundedBy>
      <app:code>12</app:code>
      <app:area uom="m2">10.5</app:area>
      <app:open>true</app:open>
      <app:surveyed>2020-05-01</app:surveyed>
      <app:updated>2021-02-03T04:05:06Z</app:updated>
      <app:owner><app:person><app:name>Ann</app:name></app:person></app:owner>
      <app:tag>a</app:tag><app:tag>b</app:tag>
      <app:note xsi:nil="true"/>
      <app:shape><gml:Polygon srsName="urn:ogc:def:crs:EPSG::4326" gml:id="p1">
        <gml:exterior><gml:LinearRing><gml:posList>46 7 46 8 47 8 47 7 46 7</gml:posList></gml:LinearRing></gml:exterior>
        <gml:interior><gml:LinearRing><gml:posList>46.2 7.2 46.4 7.2 46.4 7.4 46.2 7.2</gml:posList></gml:LinearRing></gml:interior>
      </gml:Polygon></app:shape>
    </app:parcel>
  </wfs:member>
  <wfs:member>
    <app:parcel gml:id="parcel.2">
      <app:code>3000000000</app:code>
      <app:area uom="m2">7</app:area>
      <app:open>false</app:open>
      <app:surveyed>2020-06-01</app:surveyed>
      <app:updated>2021-02-03T04:05:06.5+01:00</app:updated>
      <app:note>fenced</app:note>
      <app:shape><gml:MultiSurface srsName="urn:ogc:def:crs:EPSG::4326"><gml:surfaceMember><gml:Polygon><gml:exterior><gml:LinearRing><gml:posList>46 7 46 7.5 46.5 7.5 46 7</gml:posList></gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember></gml:MultiSurface></app:shape>
    </app:parcel>
  </wfs:member>
  <wfs:member>
    <app:road gml:id="road.1">
      <app:name>Main</app:name>
      <app:centre><gml:Curve srsName="urn:ogc:def:crs:EPSG::4326"><gml:segments>
        <gml:LineStringSegment><gml:posList>46 7 46.5 7.5</gml:posList></gml:LineStringSegment>
        <gml:LineStringSegment><gml:pos>46.5 7.5</gml:pos><gml:pos>47 7.5</gml:pos></gml:LineStringSegment>
      </gml:segments></gml:Curve></app:centre>
    </app:road>
  </wfs:member>
</wfs:FeatureCollection>
