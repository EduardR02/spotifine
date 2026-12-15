(function(){let e={peak:.1,mean:.045},t=.04045,n=12.92,r=.055,i=2.4,a=.2126,o=.7152,s=.0722,c=e=>e<=t?e/n:((e+r)/1.055)**i,l=/* @__PURE__ */ new Float32Array(256);for(let e=0;e<256;e++)l[e]=c(e/255);let u=(e,t)=>a*l[e[t]]+o*l[e[t+1]]+s*l[e[t+2]],d=[.4122214708,.5363325363,.0514459929,.2119034982,.6806995451,.1073969566,.0883024619,.2817188376,.6299787005],f=[.2104542553,.793617785,-.0040720468,1.9779984951,-2.428592205,.4505937099,.0259040371,.7827717662,-.808675766],p=[1,.3963377774,.2158037573,1,-.1055613458,-.0638541728,1,-.0894841775,-1.291485548],m=[4.0767416621,-3.3077115913,.2309699292,-1.2684380046,2.6097574011,-.3413193965,-.0041960863,-.7034186147,1.707614701],[h,g,_,v,y,b,x,S,ee]=d,[C,w,T,E,D,te,O,k,A]=f,[,ne,re,,ie,j,,M,ae]=p,[oe,se,N,P,ce,F,le,ue,de]=m;function I(e,t,n,r){let i=Math.cbrt(h*e+g*t+_*n),a=Math.cbrt(v*e+y*t+b*n),o=Math.cbrt(x*e+S*t+ee*n);return r[0]=C*i+w*a+T*o,r[1]=E*i+D*a+te*o,r[2]=O*i+k*a+A*o,r}function fe(e,t,n){return I(c(e),c(t),c(n),[0,0,0])}let pe=.04,me=4.8,he=Math.cos(me),ge=Math.sin(me),_e=.6,L=.213,R=.715,z=.072,ve=0x7feb352d,ye=0x846ca68b;function be(e){return e^=e>>>16,e=Math.imul(e,ve),e^=e>>>15,e=Math.imul(e,ye),e^=e>>>16,e>>>0}let xe=e=>[be(2*e),be(2*e+1)],B={floats:{SRGB_CUT:t,SRGB_SLOPE:n,SRGB_OFFSET:r,SRGB_GAMMA:i,SRGB_LINEAR_CUT:.0031308,LUMA_R:a,LUMA_G:o,LUMA_B:s,EPS3:.001,EPS4:1e-4,EPS5:1e-5,EPS6:1e-6,ARC_LO:38,ARC_HI:156,WARM_TIP:54,GREEN_TOE:138,HAZE_FOLD:125,C_GREY:pe,GREY_L:.5,GREY_FLOOR:.3,TINT_CMAX:.12,CLAY_SOFTEN:.22,CLAY_LIFT:.04,WARM_PALE:.05,WARM_RICH:.13,WARM_BREATH:.018,WARM_KEEP:.68,WARM_FROM:22,WARM_IN:14,WARM_TO:64,WARM_OUT:6,G_SHADOW:.13,G_LIGHT:.58,G_HI_GAMMA:1.3,G_CHROMA:1.56,G_CMAX:.2,L_FLOOR:.05,G_VIBRANCE:.76,VIB_KNEE:.12,C_MEAN:.076,C_BUDGET_EXP:.9,P_PEAK:.62,P_MEAN:.33,CAP_KEEP:.6,GAMUT_TOL:1e-4,GAMUT_STEP:.88,Y_MARGIN:.995,LOCAL_GAIN:.82,DETAIL_FLOOR:.03,DETAIL_KMIN:.6,DETAIL_KMAX:1.4,HK_C:.2,HK_BLUE:.2,HK_A:he,HK_B:ge,BLOOM_MIX:.09,FALL_CHROMA:_e,POOL:.2,POOL_EXP:1.3,POOL_REACH:.6,GIVE_BACK:.85,GIVE_MAX:2.2,BAR_KNEE:.5,BAR_TAIL:.72,SEAM:44,SEAM_IN:22,SEAM_HOLD:.5,SEAM_DIM:.9,GAP:8,SPILL:16,MEAN:e.mean,NOISE_SCALE:2**24},ints:{CAP_ITER:16,NOISE_SHIFT:8},uints:{HASH_M1:ve,HASH_M2:ye},mat3:{LMS_OF_RGB:d,LAB_OF_LMS:f,LMS_OF_LAB:p,RGB_OF_LMS:m}},V=e=>e<=0?0:e>=1?1:e*e*(3-2*e);function Se(e,t,n){return{lo:Math.min(e,t-.1),mid:t,hi:Math.max(n+.02,t+.15),M:.3-.05*V((.3-t)/.25)}}function Ce(e,t,n,r=[0,0,t,n]){let i=(n,r)=>{let i=(r*t+n)*4;return e[i]<20&&e[i+1]<20&&e[i+2]<20},[a,o,s,c]=r,l=s-a,u=c-o,d=e=>{for(let t=a;t<s;t++)if(!i(t,e))return!1;return!0},f=e=>{for(let t=o;t<c;t++)if(!i(e,t))return!1;return!0};for(;o<r[1]+u*.4&&d(o);)o++;for(;c>r[3]-u*.4&&d(c-1);)c--;for(;a<r[0]+l*.4&&f(a);)a++;for(;s>r[2]-l*.4&&f(s-1);)s--;return[a,o,s,c]}function H(e,t){let{w:n,h:r}=e,i=Ne(t),a=i?i.w/i.h:null,o=[0,0,n,r];if(a){if(n/r>a){let e=Math.max(1,Math.round(r*a)),t=Math.floor((n-e)/2);o=[t,0,t+e,r]}else{let e=Math.max(1,Math.round(n/a)),t=Math.floor((r-e)/2);o=[0,t,n,t+e]}}return{shown:o,rect:Ce(e.data,n,r,o)}}function we(e){let t=e.data;for(let e=0;e<t.length;e+=4)if(u(t,e)>.012)return!1;return!0}let U=4096;function Te(e,t){let[n,r,i,a]=t,o=e.data,s=new Uint32Array(U),c=[0,0,0],u=(pe*.5)**2,d=0,f=0;for(let t=r;t<a;t+=2)for(let r=n;r<i;r+=2){let n=(t*e.w+r)*4;I(l[o[n]],l[o[n+1]],l[o[n+2]],c),s[Math.min(4095,Math.max(0,c[0]*U|0))]++,c[1]*c[1]+c[2]*c[2]<u&&f++,d++}let p=e=>{let t=Math.min(d-1,Math.floor(e*d)),n=0;for(let e=0;e<U;e++){if(n+s[e]>t)return(e+(t-n+.5)/s[e])/U;n+=s[e]}return 1};return{ex:Se(p(.05),p(.5),p(.97)),grey:f/Math.max(1,d)}}let Ee=[.07,.17];function De(e){let t=0,n=0,r=0;for(let i=0;i<e.length;i+=4)t+=e[i],n+=e[i+1],r+=e[i+2];let i=Math.max(1,e.length/4);return[Math.round(t/i),Math.round(n/i),Math.round(r/i)]}function W(e,t,n=!1){let[r,i,a,o]=t,s=o-i,c=i+Math.max(1,Math.round(s*.18)),l=i+Math.round(s*.58),d=(t,i)=>{let o=new Float32Array((i-t)*(a-r)),s=0;for(let c=t;c<i;c++){let t=(n?e.h-1-c:c)*e.w;for(let n=r;n<a;n++)o[s++]=u(e.data,(t+n)*4)}return o.length?ke(Oe(o,Math.min(o.length-1,Math.floor(o.length*.9)))):0};return{top:d(i,c),bottom:d(l,o)}}function Oe(e,t){let n=0,r=e.length-1;for(;n<r;){let i=e[n+r>>1],a=n,o=r;for(;a<=o;){for(;e[a]<i;)a++;for(;e[o]>i;)o--;if(a<=o){let t=e[a];e[a]=e[o],e[o]=t,a++,o--}}if(t<=o)r=o;else if(t>=a)n=a;else break}return e[t]}let ke=e=>Math.round(e*1e3)/1e3,G={x:3,y:5};function Ae(e,t){let[n,r,i,a]=t,o=new Float32Array(G.x*G.y*3),s=[0,0,0];for(let t=0;t<G.y;t++)for(let c=0;c<G.x;c++){let u=Math.floor(n+(i-n)*c/G.x),d=Math.max(u+1,Math.floor(n+(i-n)*(c+1)/G.x)),f=Math.floor(r+(a-r)*t/G.y),p=Math.max(f+1,Math.floor(r+(a-r)*(t+1)/G.y)),m=0,h=0,g=0,_=0;for(let t=f;t<p;t++)for(let n=u;n<d;n++){let r=(t*e.w+n)*4;m+=l[e.data[r]],h+=l[e.data[r+1]],g+=l[e.data[r+2]],_++}I(m/_,h/_,g/_,s),o.set(s,(t*G.x+c)*3)}return o}function je(e,t){let n=0;for(let r=0;r<e.length;r+=3)n+=Math.hypot(e[r]-t[r],e[r+1]-t[r+1],e[r+2]-t[r+2]);return n/(e.length/3)}function Me(e){let t=0,n=1/0;for(let r=0;r<e.length;r++){let i=0;for(let t=0;t<e.length;t++)r!==t&&(i+=je(e[r],e[t]));i<n&&(n=i,t=r)}return t}let K=e=>Math.max(1,Math.round(e-.5));function Ne(e){if(e.left==null)return null;if(e.video)return e.video;let t=e.left*e.w;return{x:t,y:0,w:e.w-t,h:e.h}}function Pe(e,t){let n=new Float32Array(t*4),r=.55*Math.max(1,e.x),i=0,a=0;for(let o=t-1;o>=0;o--){let t=e.x-(o+.5),s=o*4;t<=0?(n[s]=-t/e.w,n[s+1]=n[s+2]=n[s+3]=1):(i+=(t-a)/(e.w*(1+1.4*V((t+a)/2/r))),a=t,n[s]=i,n[s+1]=1+1.4*V(t/r),n[s+2]=1-.2*(t/Math.max(1,e.x))**1.2,n[s+3]=n[s+2]**_e)}return n}function Fe(e){let t=e.y+e.h*.44;return{cy:t,span:Math.max(1,t-e.y,e.y+e.h-t)}}function Ie(t,n,r,i=1){let{w:a,h:o}=n,s=n.px??5,c=Ne(n),l=!!n.immersive,u=c&&n.video&&l?c:null,d=!!c&&!l,{shown:f,rect:p}=H(t,n),m=p[2]-p[0],h=p[3]-p[1],{ex:g,grey:_}=Te(t,p),v=6/s,y=Math.max(a/m,o/h),b=null;if(u){let e=10/(c.w*s/m);b={x0:Math.max(0,Math.floor(c.x-44/s)),x1:Math.min(a,Math.ceil(c.x+33/s)),soft:e,ew:Math.min(m,Math.ceil(77/s/c.w*m+3*e)+2)}}return{w:a,h:o,px:s,frame:c,video:u,cover:d,immersive:l,shown:f,rect:p,rw:m,rh:h,ex:g,grey:_,seam:b,tintLab:fe(...r),scale:i,s3:Math.cbrt(i),ycap:e.peak*i*.97,local:.05*Math.max(m,h),lens:v,softer:v*3,bloomRadius:22/s,softX0:d?Math.max(0,Math.floor(c.x-3*v*3)):0,corner:18/s,measureTo:c&&l?Math.max(1,Math.floor(c.x)):a,cols:c?Pe(c,a):null,pool:d?Fe(c):null,closed:c?null:{k:y,ox:(a-m*y)/2,oy:(o-h*y)/2,cx:a*.06,radius:a*1.05}}}function Le(e){return[L+.787*e,R-R*e,z-z*e,L-L*e,R+.28500000000000003*e,z-z*e,L-L*e,R-R*e,z+.928*e]}function Re(e){let t=/* @__PURE__ */ new Uint8ClampedArray(64);for(let n=0;n<t.length;n+=4)t[n]=Math.round(e[0]*255),t[n+1]=Math.round(e[1]*255),t[n+2]=Math.round(e[2]*255),t[n+3]=255;return{data:t,w:4,h:4}}let ze=e=>{let t=String(e);return/[.e]/.test(t)?t:`${t}.0`};function Be(){let e=[];for(let[t,n]of Object.entries(B.floats))e.push(`#define ${t} ${ze(n)}`);for(let[t,n]of Object.entries(B.ints))e.push(`#define ${t} ${n}`);for(let[t,n]of Object.entries(B.uints))e.push(`#define ${t} ${n>>>0}u`);for(let[t,n]of Object.entries(B.mat3)){let r=[0,1,2].flatMap(e=>[n[e],n[3+e],n[6+e]]);e.push(`#define ${t} mat3(${r.map(ze).join(`, `)})`)}return e.push(`#define BLOCK 8`),e.join(`
`)}let Ve=`
uniform vec4 uEx;
uniform vec3 uTint;
uniform float uS3;
uniform float uYcap;

vec3 capInto(float Lo, float A, float B) {
  float cap = P_PEAK * uS3;
  float p = perceived(vec3(Lo, A, B));
  if (p > cap) {
    float c = sqrt(A * A + B * B);
    float kc = (p - Lo) / max(c, EPS6);
    float c2 = max(c * CAP_KEEP, min(c, (cap - Lo) / kc));
    A *= c2 / max(c, EPS6);
    B *= c2 / max(c, EPS6);
    Lo = min(Lo, cap - kc * c2);
  }
  for (int i = 0; i < CAP_ITER; i++) {
    vec3 rgb = linearOfLab(vec3(Lo, A, B));
    if (any(lessThan(rgb, vec3(-GAMUT_TOL))) || any(greaterThan(rgb, vec3(1.0 + GAMUT_TOL)))) {
      A *= GAMUT_STEP;
      B *= GAMUT_STEP;
      continue;
    }
    float y = lumOf(rgb);
    if (y > uYcap) {
      Lo *= cbrt(uYcap / y) * Y_MARGIN;
      continue;
    }
    break;
  }
  return vec3(Lo, A, B);
}

float keyOf(float L) {
  if (L <= uEx.y) return G_SHADOW + (uEx.w - G_SHADOW) * clamp01((L - uEx.x) / max(EPS3, uEx.y - uEx.x));
  return uEx.w + (G_LIGHT - uEx.w) * pow(clamp01((L - uEx.y) / max(EPS3, uEx.z - uEx.y)), G_HI_GAMMA);
}

vec3 gradeInto(vec3 lab) {
  float L = lab.x, A = lab.y, B = lab.z;
  float C = sqrt(A * A + B * B);
  float source = C;
  float grey = C_GREY * min(1.0, max(GREY_FLOOR, L / GREY_L));
  float tg = clamp01(1.0 - C / grey);
  if (tg > 0.0) {
    float tc = length(uTint.yz);
    if (tc > EPS4) {
      float target = min(tc, TINT_CMAX);
      A += tg * (uTint.y / tc * target - A);
      B += tg * (uTint.z / tc * target - B);
      C = sqrt(A * A + B * B);
    }
  }
  float clay = 0.0;
  float hue = -1.0;
  vec2 warmEdge = vec2(cos(radians(WARM_FROM)), sin(radians(WARM_FROM)));
  vec2 arcEdge = vec2(cos(radians(ARC_HI)), sin(radians(ARC_HI)));
  if (warmEdge.x * B - warmEdge.y * A >= 0.0 && A * arcEdge.y - B * arcEdge.x >= 0.0) {
    hue = (A == 0.0 && B == 0.0) ? 0.0 : degrees(atan(B, A));
    if (C > EPS4 && hue >= ARC_LO) {
      if (hue <= ARC_HI) {
        hue = hue < HAZE_FOLD
          ? ARC_LO + (hue - ARC_LO) / (HAZE_FOLD - ARC_LO) * (WARM_TIP - ARC_LO)
          : GREEN_TOE + (hue - HAZE_FOLD) / (ARC_HI - HAZE_FOLD) * (ARC_HI - GREEN_TOE);
      }
      clay = hue > WARM_TIP ? 0.0 : max(0.0, (hue - ARC_LO) / (WARM_TIP - ARC_LO));
      float c = C * (1.0 - CLAY_SOFTEN * clay);
      A = c * cos(radians(hue));
      B = c * sin(radians(hue));
      C = c;
    }
  }
  float Lo = (keyOf(L) + CLAY_LIFT * clay) * uS3;
  float vib = 1.0 + G_VIBRANCE * (1.0 - smooth01(source / VIB_KNEE));
  float k = C > EPS6 ? min(C * G_CHROMA * vib * sqrt(Lo / max(L, L_FLOOR)), G_CMAX) / C : 0.0;
  A *= k;
  B *= k;
  float warm = 0.0;
  if (k > 0.0 && hue >= WARM_FROM && hue <= WARM_TO) warm = smooth01(min((hue - WARM_FROM) / WARM_IN, (WARM_TO - hue) / WARM_OUT));
  if (warm > 0.0) {
    float c = sqrt(A * A + B * B);
    float genuine = smooth01((source - WARM_PALE) / (WARM_RICH - WARM_PALE));
    float kept = min(c, WARM_BREATH + (c - WARM_BREATH) * genuine);
    float f = c > EPS6 ? (c + warm * WARM_KEEP * (kept - c)) / c : 1.0;
    A *= f;
    B *= f;
  }
  return capInto(Lo, A, B);
}
`,He=`
uniform sampler2D uSumC;
uniform float uS3;
uniform float uYcap;

float kcOf() {
  vec4 s = texelFetch(uSumC, ivec2(0), 0);
  float meanC = s.x / max(1.0, s.y);
  return meanC > C_MEAN * uS3 ? pow(C_MEAN * uS3 / meanC, C_BUDGET_EXP) : 1.0;
}
`;function q({crop:e=!1,local:t=!1}={}){return`
uniform sampler2D uTex;
uniform ivec2 uDir;
uniform int uR;
${e?`uniform int uX0;`:``}
void main() {
  vec2 inv = 1.0 / vec2(textureSize(uTex, 0));
  vec2 base = (gl_FragCoord.xy${e?` + vec2(float(uX0), 0.0)`:``}) * inv;
  vec2 step = vec2(uDir) * inv;
  vec4 acc = vec4(0.0);
  for (int k = -uR; k < uR; k += 2) {
    acc += 2.0 * texture(uTex, base + step * (float(k) + 0.5));
  }
  acc += texture(uTex, base + step * float(uR));
  outColor = ${t?`vec4(acc.xw, 0.0, 1.0)`:`acc`} / float(2 * uR + 1);
}`}let J={box:q(),boxCrop:q({crop:!0}),boxLocal:q({local:!0}),sum:`
uniform sampler2D uTex;
void main() {
  ivec2 o = ivec2(gl_FragCoord.xy) * BLOCK, size = textureSize(uTex, 0);
  vec4 s = vec4(0.0);
  for (int j = 0; j < BLOCK; j++) for (int i = 0; i < BLOCK; i++) {
    ivec2 q = o + ivec2(i, j);
    if (q.x < size.x && q.y < size.y) s += texelFetch(uTex, q, 0);
  }
  outColor = s;
}`,grade:`${Ve}
uniform sampler2D uSrc;
uniform ivec2 uOrigin;
void main() {
  ivec2 p = ivec2(gl_FragCoord.xy);
  vec3 lab = labOfLinear(linOf3(texelFetch(uSrc, uOrigin + p, 0).rgb));
  outColor = vec4(gradeInto(lab), lab.x);
}`,detail:`${Ve}
uniform sampler2D uGlab;
uniform sampler2D uBase;
void main() {
  ivec2 p = ivec2(gl_FragCoord.xy);
  vec4 g = texelFetch(uGlab, p, 0), b = texelFetch(uBase, p, 0);
  float Ln = max(DETAIL_FLOOR, b.x + LOCAL_GAIN * (g.w - b.y));
  float k = min(DETAIL_KMAX, max(DETAIL_KMIN, sqrt(Ln / max(g.x, DETAIL_FLOOR))));
  vec3 lab = capInto(Ln, g.y * k, g.z * k);
  outColor = vec4(clamp(linearOfLab(lab), 0.0, 1.0), length(lab.yz));
}`,layout:`
uniform sampler2D uGraded;
uniform sampler2D uCols;
uniform bool uFramed;
uniform vec4 uFrame;
uniform vec3 uClosed;
void main() {
  ivec2 p = ivec2(gl_FragCoord.xy);
  vec2 size = vec2(textureSize(uGraded, 0));
  float u, v;
  if (uFramed) {
    vec4 col = texelFetch(uCols, ivec2(p.x, 0), 0);
    u = mirror(col.x);
    v = mirror(0.5 + ((float(p.y) + 0.5 - uFrame.y) / uFrame.w - 0.5) / col.y);
  } else {
    u = (float(p.x) + 0.5 - uClosed.x) / (size.x * uClosed.z);
    v = (float(p.y) + 0.5 - uClosed.y) / (size.y * uClosed.z);
  }
  outColor = texture(uGraded, vec2(u, v));
}`,quarter:`
uniform sampler2D uTex;
void main() {
  vec2 inv = 1.0 / vec2(textureSize(uTex, 0));
  vec2 base = floor(gl_FragCoord.xy) * 4.0;
  vec4 acc =
    texture(uTex, (base + vec2(1.0, 1.0)) * inv) +
    texture(uTex, (base + vec2(3.0, 1.0)) * inv) +
    texture(uTex, (base + vec2(1.0, 3.0)) * inv) +
    texture(uTex, (base + vec2(3.0, 3.0)) * inv);
  outColor = acc * 0.25;
}`,mix:`
uniform sampler2D uLensed;
uniform sampler2D uSofter;
uniform sampler2D uBloom;
uniform int uSoftX;
uniform sampler2D uCols;
uniform bool uFramed;
uniform bool uCover;
uniform vec4 uFrame;
uniform float uCorner;
uniform vec2 uPool;
uniform vec2 uBar;
uniform float uW;
uniform float uH;
void main() {
  ivec2 p = ivec2(gl_FragCoord.xy);
  float x = float(p.x) + 0.5, y = float(p.y) + 0.5;
  vec4 l = texelFetch(uLensed, p, 0);
  if (uCover && uFrame.x - x <= 0.0) {
    float R = uCorner;
    float dx = uFrame.x + R - x, dy = max(R - y, y - (uH - R));
    float t = dx <= 0.0 || dy <= 0.0 ? 1.0 : clamp01(R - sqrt(dx * dx + dy * dy) + 0.5);
    if (t > 0.0) l += (texelFetch(uSofter, ivec2(p.x - uSoftX, p.y), 0) - l) * t;
  }
  vec4 bl = texture(uBloom, vec2(x / uW, y / uH));
  l.rgb = mix(l.rgb, max(l.rgb, bl.rgb) * 0.72 + bl.rgb * 0.28, BLOOM_MIX);
  l.a = mix(l.a, max(l.a, bl.a), BLOOM_MIX * 0.7);
  vec3 lab = labOfLinear(l.rgb);
  float c = length(lab.yz);
  float kr = c > EPS5 ? min(GIVE_MAX, max(1.0, l.a * GIVE_BACK / c)) : 1.0;
  float f, Fc;
  if (uCover) {
    float reach = 1.0 - smooth01((uFrame.x - x) / (POOL_REACH * max(1.0, uFrame.x)));
    float drop = POOL * pow(min(1.0, abs(y - uPool.x) / uPool.y), POOL_EXP);
    f = texelFetch(uCols, ivec2(p.x, 0), 0).z * (1.0 - drop * reach);
    Fc = pow(f, FALL_CHROMA);
  } else if (uFramed) {
    vec4 col = texelFetch(uCols, ivec2(p.x, 0), 0);
    f = col.z;
    Fc = col.w;
  } else {
    float r = length(vec2(x - uBar.x, y - uH)) / uBar.y;
    f = 1.0 - (r < BAR_KNEE ? r : BAR_KNEE + (r - BAR_KNEE) * BAR_TAIL);
    Fc = pow(max(f, 0.0), FALL_CHROMA);
  }
  outColor = vec4(lab.x * f, lab.yz * (kr * Fc), 0.0);
}`,measureC:`
uniform sampler2D uLab;
uniform int uMeasureTo;
void main() {
  ivec2 o = ivec2(gl_FragCoord.xy) * BLOCK, size = textureSize(uLab, 0);
  vec4 s = vec4(0.0);
  for (int j = 0; j < BLOCK; j++) for (int i = 0; i < BLOCK; i++) {
    ivec2 q = o + ivec2(i, j);
    if (q.x < min(size.x, uMeasureTo) && q.y < size.y) s += vec4(length(texelFetch(uLab, q, 0).yz), 1.0, 0.0, 0.0);
  }
  outColor = s;
}`,measureYP:`${He}
uniform sampler2D uLab;
uniform int uMeasureTo;
void main() {
  float kc = kcOf();
  ivec2 o = ivec2(gl_FragCoord.xy) * BLOCK, size = textureSize(uLab, 0);
  vec4 s = vec4(0.0);
  for (int j = 0; j < BLOCK; j++) for (int i = 0; i < BLOCK; i++) {
    ivec2 q = o + ivec2(i, j);
    if (q.x >= min(size.x, uMeasureTo) || q.y >= size.y) continue;
    vec3 lab = texelFetch(uLab, q, 0).xyz;
    lab.yz *= kc;
    vec3 rgb = clamp(linearOfLab(lab), 0.0, 1.0);
    float y = lumOf(rgb), t = 1.0;
    if (y > uYcap) {
      t = cbrt(uYcap / y);
      y = uYcap;
    }
    s += vec4(y, perceived(lab) * t, 1.0, 0.0);
  }
  outColor = s;
}`,raw:`
uniform sampler2D uSrc;
uniform ivec2 uOrigin;
void main() {
  outColor = vec4(linOf3(texelFetch(uSrc, uOrigin + ivec2(gl_FragCoord.xy), 0).rgb), 1.0);
}`},Ue=`${He}
uniform sampler2D uLab;
uniform sampler2D uSumYP;
uniform sampler2D uEdge;
uniform float uScale;
uniform float uPx;
uniform bool uSeam;
uniform ivec2 uSeamX;
uniform vec4 uFrame;
uniform float uRw;

float gainOf() {
  vec4 s = texelFetch(uSumYP, ivec2(0), 0);
  float n = max(1.0, s.z);
  float r = P_MEAN * uS3 / max(EPS6, s.y / n);
  return min(1.0, min(MEAN * uScale / max(EPS6, s.x / n), r * r * r));
}
vec3 hazeLinear(ivec2 p, float kc, float gain) {
  vec3 lab = texelFetch(uLab, p, 0).xyz;
  vec3 rgb = clamp(linearOfLab(vec3(lab.x, lab.yz * kc)), 0.0, 1.0);
  float y = lumOf(rgb);
  if (y > uYcap) rgb *= uYcap / y;
  return rgb * gain;
}
vec3 withSeam(vec3 rgb, ivec2 p) {
  if (!uSeam || p.x < uSeamX.x || p.x >= uSeamX.y) return rgb;
  float d = (uFrame.x - (float(p.x) + 0.5)) * uPx;
  float a = d > 0.0 ? 1.0 - smooth01(d / SEAM) : 1.0 - smooth01((-d - SEAM_HOLD * SEAM_IN) / SEAM_IN);
  if (a <= 0.0) return rgb;
  float v = mirror((float(p.y) + 0.5 - uFrame.y) / uFrame.w);
  float ew = float(textureSize(uEdge, 0).x);
  vec3 light = texture(uEdge, vec2((abs(d) / uPx / uFrame.z * uRw) / ew, v)).rgb * SEAM_DIM;
  return rgb + (light - rgb) * a;
}
`;J.haze=`${Ue}
uniform uint uKey;
uniform int uW;
uniform int uH;
void main() {
  ivec2 p = ivec2(int(gl_FragCoord.x), uH - 1 - int(gl_FragCoord.y));
  vec3 e = encOf3(withSeam(hazeLinear(p, kcOf(), gainOf()), p));
  int i = (p.y * uW + p.x) * 4;
  outColor = vec4(floor(e.r * 255.0 + noiseAt(i, uKey)), floor(e.g * 255.0 + noiseAt(i + 1, uKey)), floor(e.b * 255.0 + noiseAt(i + 2, uKey)), 255.0) / 255.0;
}`,J.half=`${Ue}
uniform bool uLit;
uniform int uHalfX;
uniform int uW;
uniform int uH;
vec3 encodedAt(ivec2 p, float kc, float gain) {
  vec3 rgb = hazeLinear(p, kc, gain);
  return encOf3(uLit ? withSeam(rgb, p) : rgb);
}
void main() {
  float kc = kcOf(), gain = gainOf();
  ivec2 h = ivec2(gl_FragCoord.xy) + ivec2(uHalfX, 0);
  int x0 = 2 * h.x, y0 = 2 * h.y, x1 = min(uW - 1, x0 + 1), y1 = min(uH - 1, y0 + 1);
  vec3 s = encodedAt(ivec2(x0, y0), kc, gain) + encodedAt(ivec2(x1, y0), kc, gain) + encodedAt(ivec2(x0, y1), kc, gain) + encodedAt(ivec2(x1, y1), kc, gain);
  outColor = vec4(s / 4.0, 1.0);
}`,J.frost=`
uniform sampler2D uFrost;
uniform sampler2D uFrostLit;
uniform int uLitX;
uniform ivec2 uLitRange;
uniform mat3 uSat;
uniform float uBright;
uniform vec4 uFrame;
uniform float uPx;
uniform uint uKey;
uniform int uW;
uniform int uH;
/* The gathered twin (haze.js, parseEdge): the frost under the plane's tint,
   through --frost-edge, less the tint laid back on it. */
uniform bool uGather;
uniform ivec2 uToneX;
uniform float uGain;
uniform mat3 uEdgeSat;
uniform float uAlpha;
uniform vec3 uTint;
vec3 frosted(vec3 b) { return clamp(clamp(uSat * b, 0.0, 1.0) * uBright, 0.0, 1.0); }
vec3 gathered(vec3 v) {
  vec3 f = clamp(uEdgeSat * clamp(mix(v, uTint, uAlpha) * uGain, 0.0, 1.0), 0.0, 1.0);
  return clamp((f - uAlpha * uTint) / (1.0 - uAlpha), 0.0, 1.0);
}
void main() {
  ivec2 fp = ivec2(gl_FragCoord.xy);
  bool toneRow = uGather && fp.y >= uH;
  ivec2 p = uGather ? fp : ivec2(fp.x, uH - 1 - fp.y);
  if (toneRow) {
    /* Extra rows pack the *ungathered* frost at the rail's two columns.
       Address and dither at the original pixel, not at its atlas slot. */
    int slot = (fp.y - uH) * uW + fp.x;
    p = ivec2(slot < uH ? uToneX.x : uToneX.y, slot % uH);
  }
  vec3 v = frosted(texelFetch(uFrost, p, 0).rgb);
  if (p.x >= uLitRange.x && p.x < uLitRange.y) {
    float k = 1.0 - smooth01(((uFrame.x - 2.0 * (float(p.x) + 0.5)) * uPx - GAP) / SPILL);
    if (k > 0.0) v += (frosted(texelFetch(uFrostLit, ivec2(p.x - uLitX, p.y), 0).rgb) - v) * k;
  }
  if (uGather && !toneRow) v = gathered(v);
  int i = (p.y * uW + p.x) * 4;
  outColor = vec4(floor(v.r * 255.0 + noiseAt(i, uKey)), floor(v.g * 255.0 + noiseAt(i + 1, uKey)), floor(v.b * 255.0 + noiseAt(i + 2, uKey)), 255.0) / 255.0;
}`;function We(){let e=`#version 300 es\nprecision highp float;\nprecision highp int;\nprecision highp sampler2D;\n${Be()}\n
out vec4 outColor;

float clamp01(float v) { return clamp(v, 0.0, 1.0); }
float smooth01(float t) { t = clamp01(t); return t * t * (3.0 - 2.0 * t); }
float linOf(float c) { return c <= SRGB_CUT ? c / SRGB_SLOPE : pow((c + SRGB_OFFSET) / (1.0 + SRGB_OFFSET), SRGB_GAMMA); }
vec3 linOf3(vec3 c) { return vec3(linOf(c.r), linOf(c.g), linOf(c.b)); }
float encOf(float y) {
  y = clamp01(y);
  return y <= SRGB_LINEAR_CUT ? y * SRGB_SLOPE : (1.0 + SRGB_OFFSET) * pow(y, 1.0 / SRGB_GAMMA) - SRGB_OFFSET;
}
vec3 encOf3(vec3 c) { return vec3(encOf(c.r), encOf(c.g), encOf(c.b)); }
float cbrt(float x) { return sign(x) * pow(abs(x), 1.0 / 3.0); }
vec3 labOfLinear(vec3 c) {
  vec3 lms = LMS_OF_RGB * c;
  return LAB_OF_LMS * vec3(cbrt(lms.x), cbrt(lms.y), cbrt(lms.z));
}
vec3 linearOfLab(vec3 lab) {
  vec3 lms = LMS_OF_LAB * lab;
  return RGB_OF_LMS * (lms * lms * lms);
}
float lumOf(vec3 c) { return dot(c, vec3(LUMA_R, LUMA_G, LUMA_B)); }
float perceived(vec3 lab) { return lab.x + HK_C * length(lab.yz) + HK_BLUE * max(0.0, lab.y * HK_A + lab.z * HK_B); }
float mirror(float t) {
  float a = abs(t), m = a - 2.0 * floor(a / 2.0);
  return m <= 1.0 ? m : 2.0 - m;
}
uint hash32(uint v) {
  v ^= v >> 16;
  v *= HASH_M1;
  v ^= v >> 15;
  v *= HASH_M2;
  v ^= v >> 16;
  return v;
}
float noiseAt(int i, uint key) { return float(hash32(uint(i) ^ key) >> NOISE_SHIFT) / NOISE_SCALE; }
`;return Object.fromEntries(Object.entries(J).map(([t,n])=>[t,e+n]))}function Ge(){if(typeof OffscreenCanvas!=`function`)return null;let e=new OffscreenCanvas(1,1),t=e.getContext(`webgl2`,{alpha:!1,antialias:!1,depth:!1,stencil:!1,preserveDrawingBuffer:!1});if(!t)return null;let n=null,r=null,i=!1;function a(){if(!t.getExtension(`EXT_color_buffer_float`))throw Error(`no float render targets`);t.disable(t.DITHER);let e=o(t.VERTEX_SHADER,`#version 300 es
void main() {
  vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
  gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}`);n={};for(let[r,i]of Object.entries(We())){let a=o(t.FRAGMENT_SHADER,i),s=t.createProgram();t.attachShader(s,e),t.attachShader(s,a),t.linkProgram(s),t.deleteShader(a),n[r]={p:s,uniforms:{}}}t.deleteShader(e);for(let[e,{p:r,uniforms:i}]of Object.entries(n)){if(!t.getProgramParameter(r,t.LINK_STATUS))throw Error(`haze ${e}: ${t.getProgramInfoLog(r)}`);let n=t.getProgramParameter(r,t.ACTIVE_UNIFORMS);for(let e=0;e<n;e++){let n=t.getActiveUniform(r,e);i[n.name]={loc:t.getUniformLocation(r,n.name),type:n.type}}}r=t.createFramebuffer()}function o(e,n){let r=t.createShader(e);return t.shaderSource(r,n),t.compileShader(r),r}e.addEventListener(`webglcontextlost`,e=>{e.preventDefault(),i=!0,d()}),e.addEventListener(`webglcontextrestored`,()=>{try{a(),i=!1}catch{}}),a();let s=[],c=[],l=[],u=0;function d(){clearTimeout(u),u=0;for(let e of l)t.deleteTexture(e.t);l.length=0}function f(e,t,n,r){for(let i=0;i<e.length;i++){let a=e[i];if(a.w===t&&a.h===n&&a.format===r)return e[i]=e[e.length-1],e.pop(),a}return null}function p(e){return e===t.RG16F||e===t.RGBA8?4:e===t.RGBA16F||e===t.RG32F?8:16}function m(e,n,r=null,i=t.RGBA16F){if(!r){let t=f(c,e,n,i);if(t)return t;let r=f(l,e,n,i);if(r)return s.push(r),r}let a=t.createTexture(),o={t:a,w:e,h:n,format:i,scratchBytes:r?0:e*n*p(i)};s.push(o),t.bindTexture(t.TEXTURE_2D,a);let u=i===t.RGBA16F||i===t.RG16F?t.LINEAR:t.NEAREST;t.texParameteri(t.TEXTURE_2D,t.TEXTURE_MIN_FILTER,u),t.texParameteri(t.TEXTURE_2D,t.TEXTURE_MAG_FILTER,u),t.texParameteri(t.TEXTURE_2D,t.TEXTURE_WRAP_S,t.CLAMP_TO_EDGE),t.texParameteri(t.TEXTURE_2D,t.TEXTURE_WRAP_T,t.CLAMP_TO_EDGE);let d=i===t.RG16F||i===t.RG32F,m=i===t.RGBA8?t.UNSIGNED_BYTE:i===t.RGBA16F||i===t.RG16F?t.HALF_FLOAT:t.FLOAT;return t.texImage2D(t.TEXTURE_2D,0,i,e,n,0,d?t.RG:t.RGBA,m,r),o}function h(e){t.bindFramebuffer(t.FRAMEBUFFER,r),t.framebufferTexture2D(t.FRAMEBUFFER,t.COLOR_ATTACHMENT0,t.TEXTURE_2D,null,0),t.bindFramebuffer(t.FRAMEBUFFER,null),d();let n=e?8388608:0;for(let e of s)e.scratchBytes&&e.scratchBytes<=n?(l.push(e),n-=e.scratchBytes):t.deleteTexture(e.t);s.length=c.length=0,l.length&&(u=setTimeout(d,500))}function g(i,a,o){let{p:s,uniforms:c}=n[i];t.useProgram(s);let l=0;for(let[e,n]of Object.entries(o)){let r=c[e];if(r)switch(r.type){case t.SAMPLER_2D:t.activeTexture(t.TEXTURE0+l),t.bindTexture(t.TEXTURE_2D,n.t),t.uniform1i(r.loc,l++);break;case t.FLOAT:t.uniform1f(r.loc,n);break;case t.FLOAT_VEC2:t.uniform2fv(r.loc,n);break;case t.FLOAT_VEC3:t.uniform3fv(r.loc,n);break;case t.FLOAT_VEC4:t.uniform4fv(r.loc,n);break;case t.INT:t.uniform1i(r.loc,n);break;case t.BOOL:t.uniform1i(r.loc,+!!n);break;case t.INT_VEC2:t.uniform2iv(r.loc,n);break;case t.UNSIGNED_INT:t.uniform1ui(r.loc,n);break;case t.FLOAT_MAT3:t.uniformMatrix3fv(r.loc,!1,n)}}a?(t.bindFramebuffer(t.FRAMEBUFFER,r),t.framebufferTexture2D(t.FRAMEBUFFER,t.COLOR_ATTACHMENT0,t.TEXTURE_2D,a.t,0),t.viewport(0,0,a.w,a.h)):(t.bindFramebuffer(t.FRAMEBUFFER,null),t.viewport(0,0,e.width,e.height)),t.drawArrays(t.TRIANGLES,0,3)}function _(e,n,r=0,i=e.w,a=t.RGBA16F){let o=K(n),s=m(i,e.h,null,a),l=m(i,e.h,null,a),u=a===t.RG16F||a===t.RG32F?`boxLocal`:r?`boxCrop`:`box`,d=e;for(let e=0;e<3;e++)g(e===0?u:`box`,s,{uTex:d,uDir:[1,0],uR:o,uX0:r}),g(`box`,l,{uTex:s,uDir:[0,1],uR:o}),d=l;return c.push(s),l}function v(e,n,r,i){let a=m(Math.ceil(n/8),Math.ceil(r/8),null,t.RGBA32F);for(g(e,a,i);a.w>1||a.h>1;){let e=m(Math.ceil(a.w/8),Math.ceil(a.h/8),null,t.RGBA32F);g(`sum`,e,{uTex:a}),c.push(a),a=e}return a}function y(n,r,a,{scale:o=1,seed:s=1,frost:l=null}={}){if(i||t.isContextLost())return null;let u=Ie(n,r,a,o),{w:d,h:f,rw:p,rh:y,frame:b,ex:x}=u,[S,ee]=xe(s),C=null,w=null,T=!1;try{e.width=d,e.height=f;let r=m(n.w,n.h,new Uint8Array(n.data.buffer,n.data.byteOffset,n.data.length),t.RGBA8),i=[u.rect[0],u.rect[1]],a={uEx:[x.lo,x.mid,x.hi,x.M],uTint:u.tintLab,uS3:u.s3,uYcap:u.ycap},o=m(p,y);g(`grade`,o,{...a,uSrc:r,uOrigin:i});let s=_(o,u.local,0,p,t.RG16F),h=m(p,y);g(`detail`,h,{...a,uGlab:o,uBase:s}),c.push(s,o);let E=b?[b.x,b.y,b.w,b.h]:[0,0,1,1],D=u.cols?m(d,1,u.cols,t.RGBA32F):m(1,1,/* @__PURE__ */ new Float32Array(4),t.RGBA32F),te=u.closed?[u.closed.ox,u.closed.oy,u.closed.k]:[0,0,1],O=m(d,f);g(`layout`,O,{uGraded:h,uCols:D,uFramed:!!b,uFrame:E,uClosed:te}),c.push(h);let k=_(O,u.lens),A=u.cover?Math.max(0,Math.ceil(b.x-.5)-3*K(u.softer)):0,ne=u.cover&&A<d?_(O,u.softer,A,d-A):k,re=m(Math.max(1,Math.ceil(d/4)),Math.max(1,Math.ceil(f/4)));g(`quarter`,re,{uTex:k});let ie=_(re,Math.max(1,u.bloomRadius/4));c.push(O,re);let j=m(d,f);g(`mix`,j,{uLensed:k,uSofter:ne,uBloom:ie,uSoftX:A,uCols:D,uFramed:!!b,uCover:u.cover,uFrame:E,uCorner:u.corner,uPool:u.pool?[u.pool.cy,u.pool.span]:[0,1],uBar:u.closed?[u.closed.cx,u.closed.radius]:[0,1],uW:d,uH:f}),c.push(k,ie),ne!==k&&c.push(ne);let M=Math.min(d,u.measureTo),ae={uSumC:v(`measureC`,M,f,{uLab:j,uMeasureTo:M}),uS3:u.s3,uYcap:u.ycap},oe=v(`measureYP`,M,f,{...ae,uLab:j,uMeasureTo:M}),se=r;if(u.seam){let e=m(u.seam.ew,y);g(`raw`,e,{uSrc:r,uOrigin:i}),se=_(e,u.seam.soft),c.push(e)}let N={...ae,uLab:j,uSumYP:oe,uEdge:se,uScale:u.scale,uPx:u.px,uSeam:!!u.seam,uSeamX:u.seam?[u.seam.x0,u.seam.x1]:[0,0],uFrame:E,uRw:p,uW:d,uH:f};g(`haze`,null,{...N,uKey:S});let P;if(b&&!u.immersive){let e=Math.min(d-1,Math.ceil(b.x)),n=d-e,r=new Uint8Array(n*f*4);t.readPixels(e,0,n,f,t.RGBA,t.UNSIGNED_BYTE,r),P=W({data:r,w:n,h:f},[0,0,n,f],!0)}else P=W(n,u.shown);C=e.transferToImageBitmap();let ce=null,F=null;if(l){let n=Math.ceil(d/2),r=Math.ceil(f/2),i=l.sigma/2,a=m(n,r);g(`half`,a,{...N,uLit:!1,uHalfX:0});let o=_(a,i);c.push(a);let s=o,p=0,h=0,v=0;if(u.seam&&u.seam.x0<u.seam.x1){let e=3*K(i);h=Math.max(0,Math.floor(u.seam.x0/2)-e),v=Math.min(n,Math.ceil(u.seam.x1/2)+e),p=Math.max(0,h-e);let t=m(Math.min(n,v+e)-p,r);g(`half`,t,{...N,uLit:!0,uHalfX:p}),s=_(t,i),c.push(t)}e.width=n,e.height=r;let y=Le(l.saturate),b=l.edge,x=Le(b?.saturate??1),S=Ee.map(e=>Math.min(n-1,Math.floor(n*e))),C={uFrost:o,uFrostLit:s,uLitX:p,uLitRange:[h,v],uSat:[y[0],y[3],y[6],y[1],y[4],y[7],y[2],y[5],y[8]],uBright:l.brightness,uFrame:E,uPx:u.px,uKey:ee,uW:n,uH:r,uGather:!1,uToneX:S,uGain:b?.gain??1,uEdgeSat:[x[0],x[3],x[6],x[1],x[4],x[7],x[2],x[5],x[8]],uAlpha:b?.alpha??0,uTint:b?.tint??[0,0,0]};g(`frost`,null,C);let T=S.length*r*4;if(!b){let e=new Uint8Array(T);S.forEach((n,i)=>{t.readPixels(n,0,1,r,t.RGBA,t.UNSIGNED_BYTE,e,i*r*4)}),F=De(e)}if(w=e.transferToImageBitmap(),b){let i=r+Math.ceil(S.length*r/n);e.height=i,g(`frost`,null,{...C,uGather:!0});let a=new Uint8Array(n*i*4);t.readPixels(0,0,n,i,t.RGBA,t.UNSIGNED_BYTE,a);let o=n*r*4;ce={data:new Uint8ClampedArray(a.buffer,0,o),w:n,h:r},F=De(a.subarray(o,o+T))}}return t.isContextLost()?null:(T=!0,{bitmap:C,frost:w,gather:ce,tone:F,grey:u.grey,light:P})}finally{T||(C?.close(),w?.close()),h(T),e.width=e.height=1}}return{render:y,context:t}}let Ke=new OffscreenCanvas(360,360),Y=Ke.getContext(`2d`);Y.imageSmoothingQuality=`high`;let X=new OffscreenCanvas(360,360).getContext(`2d`,{willReadFrequently:!0}),Z=null,Q=null,$=null,qe=1;function Je(e){let t=e.displayWidth||e.width,n=e.displayHeight||e.height;if(!t||!n)return;let r=360/Math.max(t,n),i=Math.max(8,Math.round(t*r)),a=Math.max(8,Math.round(n*r));Y.clearRect(0,0,i,a),Y.drawImage(e,0,0,i,a);try{return X.clearRect(0,0,i,a),X.drawImage(Ke,0,0,i,a,0,0,i,a),{data:X.getImageData(0,0,i,a).data,w:i,h:a}}catch{return Ke.width=360,X.canvas.width=360,Y.imageSmoothingQuality=`high`,null}}let Ye=(e,t)=>({top:Math.max(e.top,t.top),bottom:Math.max(e.bottom,t.bottom)}),Xe={top:1,bottom:1};function Ze(e,t,n){if(!Z)return null;try{return Z.render(e,t.geo,t.tint,n)}catch(e){return console.warn(`haze: GPU render failed.`,e),Z=!1,null}}function Qe(e,t,n=null,r=void 0){let i=performance.now(),a=Ze(t??Re(e.tint),e,{scale:e.scale,seed:qe++,frost:e.frost??null});if(!a)return;let o=t?n?Ye(n,a.light):a.light:Xe;postMessage({type:`haze`,seq:e.seq,key:e.key,fade:e.fade,bitmap:a.bitmap,frost:a.frost,gather:a.gather,tone:a.tone,grey:a.grey,light:o,distance:r,gpu:!0,ms:performance.now()-i},[a.bitmap,a.frost,a.gather?.data.buffer].filter(Boolean))}onmessage=({data:e})=>{switch(e.type){case`init`:try{Z=Ge()??!1}catch(e){console.warn(`haze: WebGL2 unavailable.`,e),Z=!1}postMessage({type:`ready`});break;case`render`:if(e.source!==void 0){let t=e.source?Je(e.source):null;if(e.source?.close(),t===void 0)break;if(t&&e.video&&!e.allowBlank&&we(t)){postMessage({type:`blank`,seq:e.seq});break}Q?.key!==e.key&&($=null),Q={key:e.key,src:t}}if(Q?.key!==e.key)break;Qe(e,Q.src,$?.key===e.key?$.light:null);break;case`sample`:{let t=Q?.key===e.key&&Q.src?Je(e.frame):null;if(e.frame.close(),!t)break;let n=W(t,H(t,e.geo).shown);$?.key!==e.key&&($={key:e.key,frames:[Q.src],light:W(Q.src,H(Q.src,e.geo).shown)});let r=$.light;$.frames.push(t),$.light=Ye(r,n),($.light.top>r.top+.02||$.light.bottom>r.bottom+.02)&&postMessage({type:`light`,key:e.key,light:$.light});break}case`dropLoop`:$?.key===e.key&&($=null);break;case`settle`:{if(!$||$.key!==e.key||Q?.key!==e.key){postMessage({type:`done`,seq:e.seq,key:e.key,light:null});break}let{frames:t,light:n}=$;$=null;let r=t.map(t=>Ae(t,H(t,e.geo).rect)),i=Me(r),a=i===0?0:je(r[i],r[0]);a>.08?(Q={key:e.key,src:t[i]},Qe(e,Q.src,n,a)):postMessage({type:`done`,seq:e.seq,key:e.key,light:n,distance:a});break}}}})();