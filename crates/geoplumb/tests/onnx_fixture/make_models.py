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
