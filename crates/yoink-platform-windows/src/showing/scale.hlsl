// Makes a picture larger or smaller, one direction after the other. How much each old
// pixel counts for a new one was worked out before (scale.rs).

Texture2D<float4> picture : register(t0);
// For each new pixel: the first old one that counts, then how much that one and those
// after it do.
Buffer<float> weights : register(t1);

cbuffer About : register(b0)
{
    // How many old pixels count for a new one.
    int count;
    // 1 from left to right, 0 from top to bottom.
    int across;
    // The last old pixel in this direction.
    int last;
    // The row of the picture that is the first one of the target.
    int below;
    // How many of its rows are missing at the top of the texture.
    int above;
    // How many old pixels a new one is.
    float ratio;
    // No new pixel is darker or lighter than all old ones that are so near.
    float near_by;
    float unused;
};

// A triangle around everything.
float4 everything(uint corner : SV_VertexID) : SV_Position
{
    return float4(corner == 1 ? 3 : -1, corner == 2 ? -3 : 1, 0, 1);
}

float4 pixel(float4 at : SV_Position) : SV_Target
{
    int2 here = int2(at.xy) + int2(0, below);
    int along = across ? here.x : here.y;
    int row = along * (count + 1);
    int first = (int)weights[row];
    float middle = (along + 0.5) * ratio - 0.5;
    float3 sum = 0, low = 1, high = 0;
    [loop]
    for (int n = 0; n < count; n++)
    {
        int old = clamp(first + n, 0, last);
        int3 spot = across ? int3(old, here.y - above, 0) : int3(here.x, old - above, 0);
        float3 color = picture.Load(spot).rgb;
        sum += color * weights[row + 1 + n];
        if (abs(first + n - middle) <= near_by)
        {
            low = min(low, color);
            high = max(high, color);
        }
    }
    return float4(clamp(sum, low, high), 1);
}
