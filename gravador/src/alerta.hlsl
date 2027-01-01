// Cola a imagem de um alerta (RGB já multiplicado pela transparência) em uma imagem NV12, um plano por vez.
// Compilado com o fxc do Windows SDK, de dentro desta pasta:
//   fxc /nologo /O3 /Qstrip_reflect /Qstrip_debug /T vs_4_0 /E onde /Fo alerta-onde.cso alerta.hlsl
//   fxc /nologo /O3 /Qstrip_reflect /Qstrip_debug /T ps_4_0 /E luz  /Fo alerta-luz.cso  alerta.hlsl
//   fxc /nologo /O3 /Qstrip_reflect /Qstrip_debug /T ps_4_0 /E cor  /Fo alerta-cor.cso  alerta.hlsl

cbuffer Lugar : register(b0) { float4 caixa; };
Texture2D imagem : register(t0);
SamplerState filtro : register(s0);

struct Ponto { float4 p : SV_Position; float2 t : TEXCOORD0; };

Ponto onde(uint i : SV_VertexID) {
    Ponto o;
    o.t = float2(i & 1, i >> 1);
    o.p = float4(lerp(caixa.xy, caixa.zw, o.t), 0, 1);
    return o;
}

static const float3 BT709 = float3(0.2126, 0.7152, 0.0722);

float4 luz(Ponto i) : SV_Target {
    float4 c = imagem.Sample(filtro, i.t);
    return float4((dot(c.rgb, BT709) * 219 + c.a * 16) / 255, 0, 0, c.a);
}

float4 cor(Ponto i) : SV_Target {
    float4 c = imagem.Sample(filtro, i.t);
    float y = dot(c.rgb, BT709);
    return float4((float2((c.b - y) / 1.8556, (c.r - y) / 1.5748) * 224 + c.a * 128) / 255, 0, c.a);
}
