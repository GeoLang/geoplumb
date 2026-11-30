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

extern "C" __global__ void normalize(
    const float* window,
    const float* mean,
    const float* standard_deviation,
    float* normalized,
    unsigned char* absent,
    unsigned int channels,
    unsigned int planes,
    unsigned int plane)
{
    unsigned int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i >= plane) {
        return;
    }
    unsigned char missing = absent[i];
    for (unsigned int c = 0; c < planes; c++) {
        float value = window[(size_t)c * plane + i];
        if (isnan(value)) {
            missing = 1;
            normalized[(size_t)c * plane + i] = 0.0f;
        } else {
            normalized[(size_t)c * plane + i] = (value - mean[c % channels]) / standard_deviation[c % channels];
        }
    }
    absent[i] = missing;
}

extern "C" __global__ void absent_at_output(
    const unsigned char* absent,
    unsigned char* output_absent,
    unsigned int input_size,
    unsigned int output_size)
{
    unsigned int col = blockIdx.x * blockDim.x + threadIdx.x;
    unsigned int row = blockIdx.y * blockDim.y + threadIdx.y;
    if (col >= output_size || row >= output_size) {
        return;
    }
    unsigned char missing = 1;
    if (output_size >= input_size) {
        unsigned int factor = output_size / input_size;
        missing = absent[(size_t)(row / factor) * input_size + col / factor];
    } else {
        unsigned int factor = input_size / output_size;
        for (unsigned int dy = 0; dy < factor; dy++) {
            for (unsigned int dx = 0; dx < factor; dx++) {
                missing &= absent[(size_t)(row * factor + dy) * input_size + col * factor + dx];
            }
        }
    }
    output_absent[(size_t)row * output_size + col] = missing;
}

extern "C" __global__ void crop_prediction(
    const float* prediction,
    const unsigned char* absent,
    float* cropped,
    unsigned int channels,
    unsigned int size,
    unsigned int halo)
{
    unsigned int kept = size - 2 * halo;
    unsigned int col = blockIdx.x * blockDim.x + threadIdx.x;
    unsigned int row = blockIdx.y * blockDim.y + threadIdx.y;
    if (col >= kept || row >= kept) {
        return;
    }
    size_t window_index = (size_t)(row + halo) * size + col + halo;
    for (unsigned int c = 0; c < channels; c++) {
        cropped[(size_t)c * kept * kept + (size_t)row * kept + col] = absent[window_index]
            ? __int_as_float(0x7fc00000)
            : prediction[(size_t)c * size * size + window_index];
    }
}

__device__ float edge_weight(unsigned int offset, unsigned int kept, unsigned int overlap)
{
    if (overlap == 0) {
        return 1.0f;
    }
    float rising = ((float)offset + 0.5f) / (float)overlap;
    float falling = ((float)(kept - offset) - 0.5f) / (float)overlap;
    return fminf(fminf(rising, falling), 1.0f);
}

extern "C" __global__ void pack_prediction(
    const float* prediction,
    const unsigned char* absent,
    float* packed,
    unsigned int channels,
    unsigned int size,
    unsigned int halo,
    unsigned int overlap,
    unsigned int stride)
{
    unsigned int x = blockIdx.x * blockDim.x + threadIdx.x;
    unsigned int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= stride || y >= stride) {
        return;
    }
    unsigned int kept = size - 2 * halo;
    size_t block_plane = (size_t)stride * stride;
    size_t cell = (size_t)y * stride + x;
    for (unsigned int block = 0; block < 4; block++) {
        unsigned int east = block % 2;
        unsigned int south = block / 2;
        unsigned int u = east * stride + x;
        unsigned int v = south * stride + y;
        size_t first_channel = (size_t)block * (channels + 1);
        size_t window_index = (size_t)(halo + v) * size + halo + u;
        bool outside = u >= kept || v >= kept || absent[window_index];
        float weight = outside ? 0.0f : edge_weight(u, kept, overlap) * edge_weight(v, kept, overlap);
        for (unsigned int c = 0; c < channels; c++) {
            packed[(first_channel + c) * block_plane + cell] = outside
                ? 0.0f
                : prediction[(size_t)c * size * size + window_index] * weight;
        }
        packed[(first_channel + channels) * block_plane + cell] = weight;
    }
}

extern "C" __global__ void blend(
    const float* packed,
    float* blended,
    unsigned int channels,
    unsigned int stride)
{
    unsigned int x = blockIdx.x * blockDim.x + threadIdx.x;
    unsigned int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= stride || y >= stride) {
        return;
    }
    unsigned int span = 2 * stride;
    size_t input_plane = (size_t)span * span;
    for (unsigned int c = 0; c < channels; c++) {
        float sum = 0.0f;
        float weight = 0.0f;
        for (unsigned int block = 0; block < 4; block++) {
            unsigned int east = block % 2;
            unsigned int south = block / 2;
            size_t pixel = (size_t)((1 - south) * stride + y) * span + (1 - east) * stride + x;
            size_t first_channel = (size_t)block * (channels + 1);
            sum += packed[(first_channel + c) * input_plane + pixel];
            weight += packed[(first_channel + channels) * input_plane + pixel];
        }
        blended[(size_t)c * stride * stride + (size_t)y * stride + x] = weight > 0.0f ? sum / weight : __int_as_float(0x7fc00000);
    }
}

extern "C" __global__ void classes(
    const float* scores,
    float* classes,
    unsigned int channels,
    unsigned int plane,
    unsigned int rule,
    float threshold)
{
    unsigned int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i >= plane) {
        return;
    }
    unsigned int best = 0;
    float best_score = scores[i];
    bool missing = isnan(best_score);
    for (unsigned int c = 1; c < channels; c++) {
        float score = scores[(size_t)c * plane + i];
        missing = missing || isnan(score);
        if (score > best_score) {
            best = c;
            best_score = score;
        }
    }
    float first = scores[i];
    float value;
    // CudaDevice::classes passes rule 0 for a sigmoid threshold, 1 for the argmax, 2 for class codes
    if (missing) {
        value = __int_as_float(0x7fc00000);
    } else if (rule == 0) {
        value = 1.0f / (1.0f + expf(-first)) >= threshold ? 1.0f : 0.0f;
    } else if (rule == 1) {
        value = (float)best;
    } else {
        value = first;
    }
    classes[i] = value;
}

template <typename T>
__device__ void codes_to_float(const T* codes, float* values, unsigned int len)
{
    for (unsigned int i = blockIdx.x * blockDim.x + threadIdx.x; i < len; i += blockDim.x * gridDim.x) {
        values[i] = (float)codes[i];
    }
}

extern "C" __global__ void codes_i64_to_float(const long long* codes, float* values, unsigned int len)
{
    codes_to_float(codes, values, len);
}

extern "C" __global__ void codes_i32_to_float(const int* codes, float* values, unsigned int len)
{
    codes_to_float(codes, values, len);
}

extern "C" __global__ void codes_u8_to_float(const unsigned char* codes, float* values, unsigned int len)
{
    codes_to_float(codes, values, len);
}
