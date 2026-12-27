// SPDX-License-Identifier: MPL-2.0
#version 300 es
precision highp float;
in vec2 uv;
out vec4 color;
uniform sampler2D luma;
uniform sampler2D chroma;
uniform vec2 crop;
uniform vec2 siting;
uniform vec2 weights;
uniform vec4 range_yc;
uniform int transfer;
uniform bool wide;
uniform float peak;

const float WHITE = 203.0;

vec3 pq(vec3 v) {
    vec3 p = pow(v, vec3(32.0/2523.0));
    return 10000.0 * pow(max(p - 3424.0/4096.0, 0.0) /
        (2413.0/128.0 - (2392.0/128.0)*p), vec3(16384.0/2610.0));
}

vec3 to_pq(vec3 light) {
    vec3 p = pow(light/10000.0, vec3(2610.0/16384.0));
    return pow((3424.0/4096.0 + 2413.0/128.0*p) / (1.0 + 2392.0/128.0*p), vec3(2523.0/32.0));
}

// Report ITU-R BT.2390, 5.4.1: below the knee nothing changes, above it a spline bends the film's peak down to white.
vec3 squeeze(vec3 v) {
    float top = to_pq(vec3(peak)).x;
    float white = to_pq(vec3(WHITE)).x/top;
    float knee = 1.5*white-0.5;
    vec3 e = min(v/top, 1.0);
    vec3 t = clamp((e-knee)/(1.0-knee), 0.0, 1.0);
    vec3 bent = (2.0*t*t*t-3.0*t*t+1.0)*knee + (t*t*t-2.0*t*t+t)*(1.0-knee) + (3.0*t*t-2.0*t*t*t)*white;
    return pq(mix(bent, e, lessThan(e, vec3(knee)))*top)/WHITE;
}

// Squeezing the strongest colour and scaling the others keeps the hue but leaves fire red.
// Squeezing each one alone turns it white. Halfway comes closest to libplacebo.
vec3 tone(vec3 v) {
    float strongest = max(v.r, max(v.g, v.b));
    vec3 scaled = pq(v)*squeeze(vec3(strongest)).x/max(pq(vec3(strongest)).x, 1e-4);
    return 0.5*(scaled+squeeze(v));
}

vec3 hlg(vec3 v) {
    vec3 scene = mix(v*v/3.0, (exp((v-0.55991073)/0.17883277)+0.28466892)/12.0,
                     greaterThan(v,vec3(0.5)));
    return 1000.0 * scene * pow(dot(scene,vec3(0.2627,0.6780,0.0593)),0.2);
}

void main() {
    vec2 tc = uv * crop;
    float y = (texture(luma,tc).r-range_yc.x)*range_yc.y;
    vec2 c = (texture(chroma,tc+siting).rg-range_yc.z)*range_yc.w;
    float r = y+2.0*(1.0-weights.x)*c.y;
    float b = y+2.0*(1.0-weights.y)*c.x;
    float g = (y-weights.x*r-weights.y*b)/(1.0-weights.x-weights.y);
    vec3 rgb=clamp(vec3(r,g,b),0.0,1.0);
    bool hdr = transfer==16 || transfer==18;
    if (hdr || wide) {
        rgb=hdr ? tone(transfer==16 ? rgb : to_pq(hlg(rgb))) : pow(rgb,vec3(2.2));
        if (wide) {
            rgb=mat3(1.6605,-0.1246,-0.0182,
                     -0.5876,1.1329,-0.1006,
                     -0.0728,-0.0083,1.1187)*rgb;
        }
        rgb=pow(clamp(rgb,0.0,1.0),vec3(1.0/2.2));
    }
    color=vec4(rgb,1.0);
}
