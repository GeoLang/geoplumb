extern "C" __global__ void copy_window(
    const float* source,
    float* destination,
    unsigned int source_cols,
    unsigned int source_rows,
    unsigned int destination_cols,
    unsigned int destination_rows,
    unsigned int source_col0,
    unsigned int source_row0,
    unsigned int destination_col0,
    unsigned int destination_row0,
    unsigned int cols,
    unsigned int rows)
{
    unsigned int x = blockIdx.x * blockDim.x + threadIdx.x;
    unsigned int y = blockIdx.y * blockDim.y + threadIdx.y;
    unsigned int channel = blockIdx.z;
    if (x >= cols || y >= rows) {
        return;
    }
    size_t source_index = (size_t)channel * source_cols * source_rows
        + (size_t)(source_row0 + y) * source_cols + source_col0 + x;
    size_t destination_index = (size_t)channel * destination_cols * destination_rows
        + (size_t)(destination_row0 + y) * destination_cols + destination_col0 + x;
    destination[destination_index] = source[source_index];
}

extern "C" __global__ void fill(float* values, float value, unsigned int len)
{
    for (unsigned int i = blockIdx.x * blockDim.x + threadIdx.x; i < len; i += blockDim.x * gridDim.x) {
        values[i] = value;
    }
}
