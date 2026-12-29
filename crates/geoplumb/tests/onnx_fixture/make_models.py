import numpy as np
import onnx
from onnx import TensorProto, helper, numpy_helper

SIZE = 16


def save(name, nodes, initializers, scores_type=TensorProto.FLOAT):
    image = helper.make_tensor_value_info("image", TensorProto.FLOAT, [1, 1, SIZE, SIZE])
    scores = helper.make_tensor_value_info("scores", scores_type, [1, 1, SIZE, SIZE])
    graph = helper.make_graph(nodes, name, [image], [scores], initializers)
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 17)])
    model.ir_version = 8
    onnx.checker.check_model(model)
    onnx.save(model, f"{name}.onnx")


save(
    "box_sum",
    [helper.make_node("Conv", ["image", "ones"], ["scores"], pads=[1, 1, 1, 1])],
    [numpy_helper.from_array(np.ones((1, 1, 3, 3), np.float32), "ones")],
)

column = np.tile(np.arange(SIZE, dtype=np.float32), (SIZE, 1)).reshape(1, 1, SIZE, SIZE)
save(
    "window_column",
    [
        helper.make_node("Mul", ["image", "zero"], ["ignored"]),
        helper.make_node("Add", ["ignored", "column"], ["scores"]),
    ],
    [
        numpy_helper.from_array(np.zeros((1,), np.float32), "zero"),
        numpy_helper.from_array(column, "column"),
    ],
)

save(
    "class_codes",
    [
        helper.make_node("Greater", ["image", "zero"], ["positive"]),
        helper.make_node("Cast", ["positive"], ["scores"], to=TensorProto.INT64),
    ],
    [numpy_helper.from_array(np.zeros((1,), np.float32), "zero")],
    scores_type=TensorProto.INT64,
)


def save_graph(name, inputs, outputs, nodes, initializers):
    graph = helper.make_graph(nodes, name, inputs, outputs, initializers)
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 17)])
    model.ir_version = 8
    onnx.checker.check_model(model)
    onnx.save(model, f"{name}.onnx")


def tensor(name, shape, element=TensorProto.FLOAT):
    return helper.make_tensor_value_info(name, element, shape)


save_graph(
    "two_inputs",
    [tensor("first", [1, 1, SIZE, SIZE]), tensor("second", [1, 2, SIZE, SIZE])],
    [tensor("scores", [1, 1, SIZE, SIZE])],
    [
        helper.make_node("Concat", ["first", "second"], ["stacked"], axis=1),
        helper.make_node("Conv", ["stacked", "weights"], ["scores"]),
    ],
    [numpy_helper.from_array(np.array([1, 10, 100], np.float32).reshape(1, 3, 1, 1), "weights")],
)

save_graph(
    "upscale",
    [tensor("image", [1, 1, SIZE, SIZE])],
    [tensor("scores", [1, 1, 2 * SIZE, 2 * SIZE])],
    [
        helper.make_node(
            "Resize",
            ["image", "", "scales"],
            ["scores"],
            mode="nearest",
            coordinate_transformation_mode="asymmetric",
            nearest_mode="floor",
        )
    ],
    [numpy_helper.from_array(np.array([1, 1, 2, 2], np.float32), "scales")],
)

save_graph(
    "downscale",
    [tensor("image", [1, 1, SIZE, SIZE])],
    [tensor("scores", [1, 1, SIZE // 4, SIZE // 4])],
    [helper.make_node("AveragePool", ["image"], ["scores"], kernel_shape=[4, 4], strides=[4, 4])],
    [],
)

save_graph(
    "scene",
    [tensor("image", [1, 1, SIZE, SIZE])],
    [tensor("scores", [1, 2])],
    [
        helper.make_node("GlobalAveragePool", ["image"], ["pooled"]),
        helper.make_node("Flatten", ["pooled"], ["mean"]),
        helper.make_node("Neg", ["mean"], ["negated"]),
        helper.make_node("Concat", ["mean", "negated"], ["scores"], axis=1),
    ],
    [],
)

save_graph(
    "two_outputs",
    [tensor("image", [1, 1, SIZE, SIZE])],
    [tensor("plus", [1, 1, SIZE, SIZE]), tensor("minus", [1, 1, SIZE, SIZE])],
    [
        helper.make_node("Add", ["image", "one"], ["plus"]),
        helper.make_node("Sub", ["image", "one"], ["minus"]),
    ],
    [numpy_helper.from_array(np.ones((1,), np.float32), "one")],
)

# boxes in window pixels, x1 y1 x2 y2: one kept, one under the score threshold,
# one centred in a 2 px halo, one crossing the east edge of the kept centre
save_graph(
    "boxes",
    [tensor("image", [1, 1, SIZE, SIZE])],
    [
        tensor("boxes", ["N", 4]),
        tensor("scores", ["N"]),
        tensor("labels", ["N"], TensorProto.INT64),
    ],
    [
        helper.make_node("ReduceSum", ["image"], ["sum"], keepdims=0),
        helper.make_node("Mul", ["sum", "zero"], ["nothing"]),
        helper.make_node("Add", ["fixed_boxes", "nothing"], ["boxes"]),
        helper.make_node("Add", ["fixed_scores", "nothing"], ["scores"]),
        helper.make_node("Identity", ["fixed_labels"], ["labels"]),
    ],
    [
        numpy_helper.from_array(np.zeros((), np.float32), "zero"),
        numpy_helper.from_array(
            np.array([[2, 2, 6, 6], [8, 8, 10, 10], [0, 0, 2, 2], [10, 4, 16, 8]], np.float32),
            "fixed_boxes",
        ),
        numpy_helper.from_array(np.array([0.9, 0.2, 0.9, 0.9], np.float32), "fixed_scores"),
        numpy_helper.from_array(np.array([1, 2, 3, 4], np.int64), "fixed_labels"),
    ],
)

# masks in window pixels: an L with one pixel under the 0.5 cutoff, two
# separate pieces, and a full box crossing the east edge of the kept centre
instance_masks = np.zeros((3, 1, SIZE, SIZE), np.float32)
instance_masks[0, 0, 2:8, 2:4] = 0.9
instance_masks[0, 0, 6:8, 4:8] = 0.9
instance_masks[0, 0, 3, 6] = 0.4
instance_masks[1, 0, 9:11, 9:11] = 0.9
instance_masks[1, 0, 12, 12] = 0.9
instance_masks[2, 0, 4:8, 10:16] = 0.9
save_graph(
    "instances",
    [tensor("image", [1, 1, SIZE, SIZE])],
    [
        tensor("boxes", ["N", 4]),
        tensor("scores", ["N"]),
        tensor("labels", ["N"], TensorProto.INT64),
        tensor("masks", ["N", 1, SIZE, SIZE]),
    ],
    [
        helper.make_node("ReduceSum", ["image"], ["sum"], keepdims=0),
        helper.make_node("Mul", ["sum", "zero"], ["nothing"]),
        helper.make_node("Add", ["fixed_boxes", "nothing"], ["boxes"]),
        helper.make_node("Add", ["fixed_scores", "nothing"], ["scores"]),
        helper.make_node("Identity", ["fixed_labels"], ["labels"]),
        helper.make_node("Add", ["fixed_masks", "nothing"], ["masks"]),
    ],
    [
        numpy_helper.from_array(np.zeros((), np.float32), "zero"),
        numpy_helper.from_array(
            np.array([[2, 2, 8, 8], [9, 9, 13, 13], [10, 4, 16, 8]], np.float32),
            "fixed_boxes",
        ),
        numpy_helper.from_array(np.array([0.9, 0.9, 0.9], np.float32), "fixed_scores"),
        numpy_helper.from_array(np.array([1, 2, 3], np.int64), "fixed_labels"),
        numpy_helper.from_array(instance_masks, "fixed_masks"),
    ],
)

# three dates of one channel weighted 1, 10 and 100 and summed
save_graph(
    "dates",
    [tensor("image", [1, 3, 1, SIZE, SIZE])],
    [tensor("scores", [1, 1, SIZE, SIZE])],
    [
        helper.make_node("Mul", ["image", "weights"], ["weighted"]),
        helper.make_node("ReduceSum", ["weighted", "axes"], ["scores"], keepdims=0),
    ],
    [
        numpy_helper.from_array(np.array([1, 10, 100], np.float32).reshape(1, 3, 1, 1, 1), "weights"),
        numpy_helper.from_array(np.array([1], np.int64), "axes"),
    ],
)

# class 0 where the three normalized channels add up to more than 0.1
BUILDING_SIZE = 96
save_graph(
    "bright_buildings",
    [tensor("image", [1, 3, BUILDING_SIZE, BUILDING_SIZE])],
    [tensor("logits", [1, 2, BUILDING_SIZE, BUILDING_SIZE])],
    [helper.make_node("Conv", ["image", "weights", "bias"], ["logits"])],
    [
        numpy_helper.from_array(
            np.array([[1, 1, 1], [-1, -1, -1]], np.float32).reshape(2, 3, 1, 1), "weights"
        ),
        numpy_helper.from_array(np.array([-0.1, 0.1], np.float32), "bias"),
    ],
)
