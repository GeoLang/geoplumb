import multiprocessing
import pickle
from pathlib import Path

import numpy as np
import pytest

import geoplumb

FIXTURE = Path(__file__).parents[2] / "geoplumb/tests/odd_overview_fixture/odd_overviews.tif"
ZARR_FIXTURE = Path(__file__).parent / "chunked_columns.zarr"
ORIGIN_X = 7.0
ORIGIN_Y = 47.0
CELL = 0.001
SIZE = 8


@pytest.fixture
def layers(tmp_path):
    path = tmp_path / "layers.toml"
    path.write_text(
        f"""
[[layer]]
name = "indices"
source = {{ kind = "cog", path = "{FIXTURE.as_posix()}" }}

[[layer]]
name = "halves"
source = {{ kind = "cog", path = "{FIXTURE.as_posix()}" }}
gray = {{ min = 0.0, max = 3.0 }}

[[layer.op]]
kind = "bandmath"
expr = "b0"
min = 0.0
max = 32.0

[[layer.op]]
kind = "reclassify"
classes = [
    {{ min = 0.0, max = 16.0, value = 1.0 }},
    {{ min = 16.0, max = 1000.0, value = 2.0 }},
]
"""
    )
    return path


@pytest.fixture
def zarr_layers(tmp_path):
    path = tmp_path / "layers.toml"
    source = f'{{ kind = "zarr", path = "{ZARR_FIXTURE.as_posix()}", array = "columns" }}'
    path.write_text(
        f"""
[[layer]]
name = "indices"
source = {source}

[[layer]]
name = "halves"
source = {source}
gray = {{ min = 0.0, max = 3.0 }}

[[layer.op]]
kind = "reclassify"
classes = [
    {{ min = 0.0, max = 16.0, value = 1.0 }},
    {{ min = 16.0, max = 1000.0, value = 2.0 }},
]
"""
    )
    return path


@pytest.fixture
def runoff_layers(layers):
    storm = """gray = { min = 0.0, max = 1.0 }
work_area = { crs = "EPSG:32632", region = [348000.0, 5201500.0, 351000.0, 5207500.0], resolution = 100.0 }

[[layer.op]]
kind = "bandmath"
expr = "b0"
min = 0.0
max = 32.0

[[layer.op]]
kind = "runoff"
rainfall_mm_per_hour = 50.0
infiltration_mm_per_hour = 0.0
duration_minutes = 30.0
roughness = 0.05

[[layer]]
name = "halves"
"""
    layers.write_text(layers.read_text().replace('[[layer]]\nname = "halves"\n', storm))
    return layers


def chips(layers, **options):
    return geoplumb.Chips(
        layers,
        image="indices",
        label="halves",
        bbox=f"{ORIGIN_X},{ORIGIN_Y - 45 * CELL},{ORIGIN_X + 33 * CELL},{ORIGIN_Y}",
        crs="EPSG:4326",
        resolution=CELL,
        size=SIZE,
        seed=3,
        block=1,
        **options,
    )


def first_pixel(sample):
    min_x, _, _, max_y = sample["bbox"]
    return round((min_x - ORIGIN_X) / CELL), round((ORIGIN_Y - max_y) / CELL)


def test_samples_hold_the_pixels_of_their_cell(layers):
    train = chips(layers, validation=0.0).split("train")
    assert len(train) == 4 * 5
    for sample in train:
        col0, row0 = first_pixel(sample)
        columns = np.arange(col0, col0 + SIZE)
        rows = np.arange(row0, row0 + SIZE)
        assert sample["image"].shape == (2, SIZE, SIZE)
        assert sample["image"].dtype == np.float32
        np.testing.assert_array_equal(sample["image"][0], np.tile(columns, (SIZE, 1)))
        np.testing.assert_array_equal(sample["image"][1], np.tile(rows[:, None], (1, SIZE)))
        np.testing.assert_array_equal(sample["mask"], np.tile(np.where(columns < 16, 1, 2), (SIZE, 1)))
        assert sample["crs"] == "EPSG:4326"


def test_stats_are_the_moments_of_the_training_chips(layers):
    sampled = chips(layers, validation=0.5)
    train = sampled.split("train")
    validation = sampled.split("validation")
    assert len(train) > 0 and len(validation) > 0
    images = np.stack([sample["image"] for sample in train]).astype(np.float64)
    np.testing.assert_allclose(sampled.mean, images.mean(axis=(0, 2, 3)))
    np.testing.assert_allclose(sampled.std, images.std(axis=(0, 2, 3)))
    masks = np.stack([sample["mask"] for sample in train])
    assert sampled.class_pixels == {int(code): int((masks == code).sum()) for code in np.unique(masks)}


def test_a_count_takes_that_many_chips(layers):
    sampled = chips(layers, validation=0.0, count=6, balanced=True)
    assert len(sampled.split("train")) == 6


def test_unknown_options_are_refused(layers):
    with pytest.raises(ValueError, match="colour"):
        chips(layers, validation=0.0, colour="red")


def read_last(dataset):
    sample = dataset[len(dataset) - 1]
    return sample["image"], sample["mask"]


# python warns on any fork of a process with threads, and forking the engine's runtime is the case under test
@pytest.mark.filterwarnings("ignore:This process .* is multi-threaded:DeprecationWarning")
@pytest.mark.parametrize("start_method", ["fork", "spawn"])
@pytest.mark.parametrize("layer_file", ["layers", "zarr_layers", "runoff_layers"])
def test_worker_processes_read_the_same_chips(request, layer_file, start_method):
    train = chips(request.getfixturevalue(layer_file), validation=0.0).split("train")
    train[0]
    copied = pickle.loads(pickle.dumps(train))
    with multiprocessing.get_context(start_method).Pool(2) as pool:
        got = pool.map_async(read_last, [train, copied]).get(timeout=60)
    want = read_last(train)
    for image, mask in got:
        np.testing.assert_array_equal(image, want[0])
        np.testing.assert_array_equal(mask, want[1])
