// Isolated CUDA memory test, without any model, inference or vLLM calls.
// nvcc -O2 -std=c++17 gpu_probe.cu -o gpu_probe
#include <cuda_runtime.h>
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <vector>

static void check(cudaError_t err) {
    if (err != cudaSuccess) {
        std::fprintf(stderr, "%s\n", cudaGetErrorString(err));
        std::exit(1);
    }
}

constexpr int active = 20, residents = 100, iterations = 100;
constexpr size_t bytes = 4 * 1024 * 1024;
constexpr size_t words = bytes / sizeof(unsigned);
constexpr size_t spill = 16 * bytes;

__global__ void advance(unsigned *data, int offset) {
    const size_t i = size_t(blockIdx.x) * blockDim.x + threadIdx.x;
    if (i < active * words) data[words * offset + i] += 1;
}

static double run(unsigned *data, unsigned *host, bool rotate) {
    check(cudaMemset(data, 0, residents * bytes));
    cudaEvent_t start, stop;
    check(cudaEventCreate(&start));
    check(cudaEventCreate(&stop));
    check(cudaEventRecord(start));
    for (int n = 0; n < iterations; ++n) {
        advance<<<active * words / 256, 256>>>(data, rotate ? (n * active) % residents : 0);
    }
    check(cudaGetLastError());
    check(cudaEventRecord(stop));
    check(cudaEventSynchronize(stop));
    float ms;
    check(cudaEventElapsedTime(&ms, start, stop));
    check(cudaEventDestroy(start));
    check(cudaEventDestroy(stop));
    for (int n = 0; n < residents; ++n) {
        check(cudaMemcpy(host, data + n * words, bytes, cudaMemcpyDeviceToHost));
        const unsigned expected = rotate ? iterations * active / residents :
                                          (n < active ? iterations : 0);
        if (!std::all_of(host, host + words, [expected](unsigned x) {return x == expected;}))
            std::exit(2);
    }
    return 1000.0 * ms / iterations;
}

static void roundtrip() {
    // Distinct deterministic bytes and a fresh allocation on restore.
    unsigned *gpu, *ram;
    const size_t len = spill / sizeof(unsigned);
    check(cudaMallocHost(&ram, spill));
    check(cudaMalloc(&gpu, spill));
    for (size_t i = 0; i < len; ++i) ram[i] = unsigned(i * 2654435761u);
    check(cudaMemcpy(gpu, ram, spill, cudaMemcpyHostToDevice));
    std::memset(ram, 0, spill);
    auto begin = std::chrono::steady_clock::now();
    check(cudaMemcpy(ram, gpu, spill, cudaMemcpyDeviceToHost));
    auto saved = std::chrono::steady_clock::now();
    check(cudaFree(gpu));
    // Temporary file includes OS caching. No durable SSD latency claim.
    auto file = std::tmpfile();
    if (!file) { std::perror("tmpfile"); std::exit(3); }
    if (std::fwrite(ram, 1, spill, file) != spill || std::fflush(file)) std::exit(4);
    std::rewind(file);
    std::memset(ram, 0, spill);
    if (std::fread(ram, 1, spill, file) != spill || std::fclose(file)) std::exit(5);
    check(cudaMalloc(&gpu, spill));
    check(cudaMemset(gpu, 0, spill));
    check(cudaDeviceSynchronize());
    auto restore = std::chrono::steady_clock::now();
    check(cudaMemcpy(gpu, ram, spill, cudaMemcpyHostToDevice));
    check(cudaDeviceSynchronize());
    auto end = std::chrono::steady_clock::now();
    std::memset(ram, 0, spill);
    check(cudaMemcpy(ram, gpu, spill, cudaMemcpyDeviceToHost));
    for (size_t i = 0; i < len; ++i)
        if (ram[i] != unsigned(i * 2654435761u)) std::exit(6);
    using Ms = std::chrono::duration<double, std::milli>;
    std::printf("PASS 64 MiB GPU->RAM->file->RAM->GPU, %.2f ms D2H, %.2f ms H2D, %.2f ms total\n",
                Ms(saved - begin).count(), Ms(end - restore).count(), Ms(end - begin).count());
    check(cudaFreeHost(ram));
    check(cudaFree(gpu));
}

int main() {
    cudaDeviceProp dev{};
    check(cudaGetDeviceProperties(&dev, 0));
    std::printf("%s, 100 buffers x 4 MiB, 20 active\n", dev.name);
    unsigned *data, *host;
    check(cudaMalloc(&data, residents * bytes));
    check(cudaMallocHost(&host, bytes));
    run(data, host, false);
    run(data, host, true);
    std::vector<double> fixed, rotating;
    for (int i = 0; i < 7; ++i) {
        if (i % 2 == 0) fixed.push_back(run(data, host, false));
        rotating.push_back(run(data, host, true));
        if (i % 2 == 1) fixed.push_back(run(data, host, false));
    }
    std::sort(fixed.begin(), fixed.end());
    std::sort(rotating.begin(), rotating.end());
    std::printf("PASS median of 7 runs x %d iterations, fixed %.1f us, rotating %.1f us\n",
                iterations, fixed[3], rotating[3]);
    check(cudaFreeHost(host));
    check(cudaFree(data));
    roundtrip();
}
