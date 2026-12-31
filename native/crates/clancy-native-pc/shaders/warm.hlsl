// Pre-allocates the driver's per-queue scratch pool (2560 B/lane, covering shaders up to 2416 B/lane)
// on a freshly created graphics queue while cold render targets are temporarily evicted (src/render/renew.rs).
//
//   dxc -T cs_6_6 -E main -O3 -Qstrip_reflect -Qstrip_debug warm.hlsl -Fo warm.dxil

RWStructuredBuffer<uint> out_buf : register(u0);

[numthreads(64, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID)
{
    uint seed = out_buf[0] ^ tid.x;
    uint tmp[640];
    [loop]
    for (uint i = 0; i < 640; i++)
    {
        uint idx = (i + seed) % 640;
        tmp[idx] = (seed ^ (i * 2654435761u)) + i;
    }
    uint acc = 0;
    [loop]
    for (uint j = 0; j < 8; j++)
    {
        uint idx = (seed + j * 79u) % 640;
        acc ^= tmp[idx];
    }
    if (tid.x == 0)
    {
        out_buf[0] = acc;
    }
}
