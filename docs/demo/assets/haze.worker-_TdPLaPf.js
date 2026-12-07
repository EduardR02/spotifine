(function(){"use strict";const ke={peak:.1,mean:.045},K=360,Pe=.04045,Ne=12.92,Ee=.055,He=2.4,Rt=.0031308,De=.2126,Ue=.7152,Xe=.0722,Ot=.001,Tt=1e-4,St=1e-5,Ft=1e-6,te=t=>t<=Pe?t/Ne:((t+Ee)/(1+Ee))**He,G=new Float32Array(256);for(let t=0;t<256;t++)G[t]=te(t/255);const Ke=(t,e)=>De*G[t[e]]+Ue*G[t[e+1]]+Xe*G[t[e+2]],ze=[.4122214708,.5363325363,.0514459929,.2119034982,.6806995451,.1073969566,.0883024619,.2817188376,.6299787005],We=[.2104542553,.793617785,-.0040720468,1.9779984951,-2.428592205,.4505937099,.0259040371,.7827717662,-.808675766],Ct=[1,.3963377774,.2158037573,1,-.1055613458,-.0638541728,1,-.0894841775,-1.291485548],Bt=[4.0767416621,-3.3077115913,.2309699292,-1.2684380046,2.6097574011,-.3413193965,-.0041960863,-.7034186147,1.707614701],[wt,Gt,It,kt,Pt,Nt,Ht,Dt,Ut]=ze,[Xt,Kt,zt,Wt,Yt,qt,jt,$t,Vt]=We;function de(t,e,o,n){const a=Math.cbrt(wt*t+Gt*e+It*o),c=Math.cbrt(kt*t+Pt*e+Nt*o),r=Math.cbrt(Ht*t+Dt*e+Ut*o);return n[0]=Xt*a+Kt*c+zt*r,n[1]=Wt*a+Yt*c+qt*r,n[2]=jt*a+$t*c+Vt*r,n}function Zt(t,e,o){return de(te(t),te(e),te(o),[0,0,0])}const Qt=38,Jt=156,eo=54,to=138,Ye=.04,oo=.5,no=.3,ro=.12,ao=.22,co=.04,uo=.05,io=.13,so=.018,lo=.68,fo=22,mo=14,ho=64,xo=6,Ao=125,_o=.97,Eo=.13,vo=.3,Mo=.58,yo=1.3,go=1.56,po=.2,bo=.05,Lo=.76,Ro=.12,Oo=.076,To=.9,So=.62,Fo=.33,Co=.6,Bo=1e-4,wo=.88,Go=.995,Io=16,ko=.05,Po=.82,No=.03,Ho=.6,Do=1.4,Uo=.2,Xo=.2,qe=4.8,Ko=Math.cos(qe),zo=Math.sin(qe),Wo=6,je=3,Yo=.09,qo=22,jo=18,$e=2.4,$o=.55,Vo=.2,Zo=1.2,Ve=.6,Qo=.2,Jo=1.3,en=.44,tn=.6,on=.85,nn=2.2,rn=.06,an=1.05,cn=.5,un=.72,ve=44,Me=22,sn=.5,Ze=1.5,ln=.9,fn=10,mn=8,hn=16,W=.213,Y=.715,q=.072,Qe=2146121005,Je=2221713035,et=24;function tt(t){return t^=t>>>16,t=Math.imul(t,Qe),t^=t>>>15,t=Math.imul(t,Je),t^=t>>>16,t>>>0}const xn=t=>[tt(2*t),tt(2*t+1)],oe={floats:{SRGB_CUT:Pe,SRGB_SLOPE:Ne,SRGB_OFFSET:Ee,SRGB_GAMMA:He,SRGB_LINEAR_CUT:Rt,LUMA_R:De,LUMA_G:Ue,LUMA_B:Xe,EPS3:Ot,EPS4:Tt,EPS5:St,EPS6:Ft,ARC_LO:Qt,ARC_HI:Jt,WARM_TIP:eo,GREEN_TOE:to,HAZE_FOLD:Ao,C_GREY:Ye,GREY_L:oo,GREY_FLOOR:no,TINT_CMAX:ro,CLAY_SOFTEN:ao,CLAY_LIFT:co,WARM_PALE:uo,WARM_RICH:io,WARM_BREATH:so,WARM_KEEP:lo,WARM_FROM:fo,WARM_IN:mo,WARM_TO:ho,WARM_OUT:xo,G_SHADOW:Eo,G_LIGHT:Mo,G_HI_GAMMA:yo,G_CHROMA:go,G_CMAX:po,L_FLOOR:bo,G_VIBRANCE:Lo,VIB_KNEE:Ro,C_MEAN:Oo,C_BUDGET_EXP:To,P_PEAK:So,P_MEAN:Fo,CAP_KEEP:Co,GAMUT_TOL:Bo,GAMUT_STEP:wo,Y_MARGIN:Go,LOCAL_GAIN:Po,DETAIL_FLOOR:No,DETAIL_KMIN:Ho,DETAIL_KMAX:Do,HK_C:Uo,HK_BLUE:Xo,HK_A:Ko,HK_B:zo,BLOOM_MIX:Yo,FALL_CHROMA:Ve,POOL:Qo,POOL_EXP:Jo,POOL_REACH:tn,GIVE_BACK:on,GIVE_MAX:nn,BAR_KNEE:cn,BAR_TAIL:un,SEAM:ve,SEAM_IN:Me,SEAM_HOLD:sn,SEAM_DIM:ln,GAP:mn,SPILL:hn,MEAN:ke.mean,NOISE_SCALE:2**et},ints:{CAP_ITER:Io,NOISE_SHIFT:32-et},uints:{HASH_M1:Qe,HASH_M2:Je},mat3:{LMS_OF_RGB:ze,LAB_OF_LMS:We,LMS_OF_LAB:Ct,RGB_OF_LMS:Bt}},ye=t=>t<=0?0:t>=1?1:t*t*(3-2*t);function An(t,e,o){return{lo:Math.min(t,e-.1),mid:e,hi:Math.max(o+.02,e+.15),M:vo-.05*ye((.3-e)/.25)}}function _n(t,e,o,n=[0,0,e,o]){const c=(f,E)=>{const m=(E*e+f)*4;return t[m]<20&&t[m+1]<20&&t[m+2]<20};let[r,i,s,g]=n;const L=s-r,S=g-i,b=f=>{for(let E=r;E<s;E++)if(!c(E,f))return!1;return!0},M=f=>{for(let E=i;E<g;E++)if(!c(f,E))return!1;return!0};for(;i<n[1]+S*.4&&b(i);)i++;for(;g>n[3]-S*.4&&b(g-1);)g--;for(;r<n[0]+L*.4&&M(r);)r++;for(;s>n[2]-L*.4&&M(s-1);)s--;return[r,i,s,g]}function ne(t,e){const{w:o,h:n}=t,a=at(e),c=a?a.w/a.h:null;let r=[0,0,o,n];if(c)if(o/n>c){const i=Math.max(1,Math.round(n*c)),s=Math.floor((o-i)/2);r=[s,0,s+i,n]}else{const i=Math.max(1,Math.round(o/c)),s=Math.floor((n-i)/2);r=[0,s,o,s+i]}return{shown:r,rect:_n(t.data,o,n,r)}}function En(t){const e=t.data;for(let o=0;o<e.length;o+=4)if(Ke(e,o)>.012)return!1;return!0}const ot=2,$=4096;function dn(t,e){const[o,n,a,c]=e,r=t.data,i=new Uint32Array($),s=[0,0,0],g=(Ye*.5)**2;let L=0,S=0;for(let M=n;M<c;M+=ot)for(let f=o;f<a;f+=ot){const E=(M*t.w+f)*4;de(G[r[E]],G[r[E+1]],G[r[E+2]],s),i[Math.min($-1,Math.max(0,s[0]*$|0))]++,s[1]*s[1]+s[2]*s[2]<g&&S++,L++}const b=M=>{const f=Math.min(L-1,Math.floor(M*L));let E=0;for(let m=0;m<$;m++){if(E+i[m]>f)return(m+(f-E+.5)/i[m])/$;E+=i[m]}return 1};return{ex:An(b(.05),b(.5),b(.97)),grey:S/Math.max(1,L)}}const vn=.18,Mn=.58,yn=[.07,.17];function nt(t){let e=0,o=0,n=0;for(let c=0;c<t.length;c+=4)e+=t[c],o+=t[c+1],n+=t[c+2];const a=Math.max(1,t.length/4);return[Math.round(e/a),Math.round(o/a),Math.round(n/a)]}function re(t,e,o=!1){const[n,a,c,r]=e,i=r-a,s=a+Math.max(1,Math.round(i*vn)),g=a+Math.round(i*Mn),L=(S,b)=>{const M=new Float32Array((b-S)*(c-n));let f=0;for(let E=S;E<b;E++){const m=(o?t.h-1-E:E)*t.w;for(let O=n;O<c;O++)M[f++]=Ke(t.data,(m+O)*4)}return M.length?pn(gn(M,Math.min(M.length-1,Math.floor(M.length*.9)))):0};return{top:L(a,s),bottom:L(g,r)}}function gn(t,e){let o=0,n=t.length-1;for(;o<n;){const a=t[o+n>>1];let c=o,r=n;for(;c<=r;){for(;t[c]<a;)c++;for(;t[r]>a;)r--;if(c<=r){const i=t[c];t[c]=t[r],t[r]=i,c++,r--}}if(e<=r)n=r;else if(e>=c)o=c;else break}return t[e]}const pn=t=>Math.round(t*1e3)/1e3,N={x:3,y:5};function bn(t,e){const[o,n,a,c]=e,r=new Float32Array(N.x*N.y*3),i=[0,0,0];for(let s=0;s<N.y;s++)for(let g=0;g<N.x;g++){const L=Math.floor(o+(a-o)*g/N.x),S=Math.max(L+1,Math.floor(o+(a-o)*(g+1)/N.x)),b=Math.floor(n+(c-n)*s/N.y),M=Math.max(b+1,Math.floor(n+(c-n)*(s+1)/N.y));let f=0,E=0,m=0,O=0;for(let I=b;I<M;I++)for(let X=L;X<S;X++){const l=(I*t.w+X)*4;f+=G[t.data[l]],E+=G[t.data[l+1]],m+=G[t.data[l+2]],O++}de(f/O,E/O,m/O,i),r.set(i,(s*N.x+g)*3)}return r}function rt(t,e){let o=0;for(let n=0;n<t.length;n+=3)o+=Math.hypot(t[n]-e[n],t[n+1]-e[n+1],t[n+2]-e[n+2]);return o/(t.length/3)}function Ln(t){let e=0,o=1/0;for(let n=0;n<t.length;n++){let a=0;for(let c=0;c<t.length;c++)n!==c&&(a+=rt(t[n],t[c]));a<o&&(o=a,e=n)}return e}const Rn=.08,ge=t=>Math.max(1,Math.round(t-.5));function at(t){if(t.left==null)return null;if(t.video)return t.video;const e=t.left*t.w;return{x:e,y:0,w:t.w-e,h:t.h}}function On(t,e){const o=new Float32Array(e*4),n=$o*Math.max(1,t.x);let a=0,c=0;for(let r=e-1;r>=0;r--){const i=t.x-(r+.5),s=r*4;if(i<=0){o[s]=-i/t.w,o[s+1]=o[s+2]=o[s+3]=1;continue}a+=(i-c)/(t.w*(1+($e-1)*ye((i+c)/2/n))),c=i,o[s]=a,o[s+1]=1+($e-1)*ye(i/n),o[s+2]=1-Vo*(i/Math.max(1,t.x))**Zo,o[s+3]=o[s+2]**Ve}return o}function Tn(t){const e=t.y+t.h*en;return{cy:e,span:Math.max(1,e-t.y,t.y+t.h-e)}}function Sn(t,e,o,n=1){const{w:a,h:c}=e,r=e.px??5,i=at(e),s=!!e.immersive,g=i&&e.video&&s?i:null,L=!!i&&!s,{shown:S,rect:b}=ne(t,e),M=b[2]-b[0],f=b[3]-b[1],{ex:E,grey:m}=dn(t,b),O=Wo/r,I=Math.max(a/M,c/f);let X=null;if(g){const l=fn/(i.w*r/M);X={x0:Math.max(0,Math.floor(i.x-ve/r)),x1:Math.min(a,Math.ceil(i.x+Ze*Me/r)),soft:l,ew:Math.min(M,Math.ceil((ve+Ze*Me)/r/i.w*M+3*l)+2)}}return{w:a,h:c,px:r,frame:i,video:g,cover:L,immersive:s,shown:S,rect:b,rw:M,rh:f,ex:E,grey:m,seam:X,tintLab:Zt(...o),scale:n,s3:Math.cbrt(n),ycap:ke.peak*n*_o,local:ko*Math.max(M,f),lens:O,softer:O*je,bloomRadius:qo/r,softX0:L?Math.max(0,Math.floor(i.x-3*O*je)):0,corner:jo/r,measureTo:i&&s?Math.max(1,Math.floor(i.x)):a,cols:i?On(i,a):null,pool:L?Tn(i):null,closed:i?null:{k:I,ox:(a-M*I)/2,oy:(c-f*I)/2,cx:a*rn,radius:a*an}}}function ct(t){return[W+(1-W)*t,Y-Y*t,q-q*t,W-W*t,Y+(1-Y)*t,q-q*t,W-W*t,Y-Y*t,q+(1-q)*t]}function Fn(t){const e=new Uint8ClampedArray(64);for(let o=0;o<e.length;o+=4)e[o]=Math.round(t[0]*255),e[o+1]=Math.round(t[1]*255),e[o+2]=Math.round(t[2]*255),e[o+3]=255;return{data:e,w:4,h:4}}const V=8,Cn=500,Bn=8*1024*1024,ut=t=>{const e=String(t);return/[.e]/.test(e)?e:`${e}.0`};function wn(){const t=[];for(const[e,o]of Object.entries(oe.floats))t.push(`#define ${e} ${ut(o)}`);for(const[e,o]of Object.entries(oe.ints))t.push(`#define ${e} ${o}`);for(const[e,o]of Object.entries(oe.uints))t.push(`#define ${e} ${o>>>0}u`);for(const[e,o]of Object.entries(oe.mat3)){const n=[0,1,2].flatMap(a=>[o[a],o[3+a],o[6+a]]);t.push(`#define ${e} mat3(${n.map(ut).join(", ")})`)}return t.push(`#define BLOCK ${V}`),t.join(`
`)}const Gn=`#version 300 es
void main() {
  vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
  gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}`,In=`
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
`,it=`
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
`,st=`
uniform sampler2D uSumC;
uniform float uS3;
uniform float uYcap;

float kcOf() {
  vec4 s = texelFetch(uSumC, ivec2(0), 0);
  float meanC = s.x / max(1.0, s.y);
  return meanC > C_MEAN * uS3 ? pow(C_MEAN * uS3 / meanC, C_BUDGET_EXP) : 1.0;
}
`;function pe({crop:t=!1,local:e=!1}={}){return`
uniform sampler2D uTex;
uniform ivec2 uDir;
uniform int uR;
${t?"uniform int uX0;":""}
void main() {
  vec2 inv = 1.0 / vec2(textureSize(uTex, 0));
  vec2 base = (gl_FragCoord.xy${t?" + vec2(float(uX0), 0.0)":""}) * inv;
  vec2 step = vec2(uDir) * inv;
  vec4 acc = vec4(0.0);
  for (int k = -uR; k < uR; k += 2) {
    acc += 2.0 * texture(uTex, base + step * (float(k) + 0.5));
  }
  acc += texture(uTex, base + step * float(uR));
  outColor = ${e?"vec4(acc.xw, 0.0, 1.0)":"acc"} / float(2 * uR + 1);
}`}const ae={box:pe(),boxCrop:pe({crop:!0}),boxLocal:pe({local:!0}),sum:`
uniform sampler2D uTex;
void main() {
  ivec2 o = ivec2(gl_FragCoord.xy) * BLOCK, size = textureSize(uTex, 0);
  vec4 s = vec4(0.0);
  for (int j = 0; j < BLOCK; j++) for (int i = 0; i < BLOCK; i++) {
    ivec2 q = o + ivec2(i, j);
    if (q.x < size.x && q.y < size.y) s += texelFetch(uTex, q, 0);
  }
  outColor = s;
}`,grade:`${it}
uniform sampler2D uSrc;
uniform ivec2 uOrigin;
void main() {
  ivec2 p = ivec2(gl_FragCoord.xy);
  vec3 lab = labOfLinear(linOf3(texelFetch(uSrc, uOrigin + p, 0).rgb));
  outColor = vec4(gradeInto(lab), lab.x);
}`,detail:`${it}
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
}`,measureYP:`${st}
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
}`},lt=`${st}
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
`;ae.haze=`${lt}
uniform uint uKey;
uniform int uW;
uniform int uH;
void main() {
  ivec2 p = ivec2(int(gl_FragCoord.x), uH - 1 - int(gl_FragCoord.y));
  vec3 e = encOf3(withSeam(hazeLinear(p, kcOf(), gainOf()), p));
  int i = (p.y * uW + p.x) * 4;
  outColor = vec4(floor(e.r * 255.0 + noiseAt(i, uKey)), floor(e.g * 255.0 + noiseAt(i + 1, uKey)), floor(e.b * 255.0 + noiseAt(i + 2, uKey)), 255.0) / 255.0;
}`,ae.half=`${lt}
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
}`,ae.frost=`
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
}`;function kn(){const t=`#version 300 es
precision highp float;
precision highp int;
precision highp sampler2D;
${wn()}
${In}`;return Object.fromEntries(Object.entries(ae).map(([e,o])=>[e,t+o]))}function Pn(){if(typeof OffscreenCanvas!="function")return null;const t=new OffscreenCanvas(1,1),e=t.getContext("webgl2",{alpha:!1,antialias:!1,depth:!1,stencil:!1,preserveDrawingBuffer:!1});if(!e)return null;let o=null,n=null,a=!1;function c(){if(!e.getExtension("EXT_color_buffer_float"))throw new Error("no float render targets");e.disable(e.DITHER);const l=r(e.VERTEX_SHADER,Gn);o={};for(const[v,x]of Object.entries(kn())){const d=r(e.FRAGMENT_SHADER,x),h=e.createProgram();e.attachShader(h,l),e.attachShader(h,d),e.linkProgram(h),e.deleteShader(d),o[v]={p:h,uniforms:{}}}e.deleteShader(l);for(const[v,{p:x,uniforms:d}]of Object.entries(o)){if(!e.getProgramParameter(x,e.LINK_STATUS))throw new Error(`haze ${v}: ${e.getProgramInfoLog(x)}`);const h=e.getProgramParameter(x,e.ACTIVE_UNIFORMS);for(let y=0;y<h;y++){const u=e.getActiveUniform(x,y);d[u.name]={loc:e.getUniformLocation(x,u.name),type:u.type}}}n=e.createFramebuffer()}function r(l,v){const x=e.createShader(l);return e.shaderSource(x,v),e.compileShader(x),x}t.addEventListener("webglcontextlost",l=>{l.preventDefault(),a=!0,S()}),t.addEventListener("webglcontextrestored",()=>{try{c(),a=!1}catch{}}),c();const i=[],s=[],g=[];let L=0;function S(){clearTimeout(L),L=0;for(const l of g)e.deleteTexture(l.t);g.length=0}function b(l,v,x,d){for(let h=0;h<l.length;h++){const y=l[h];if(y.w===v&&y.h===x&&y.format===d)return l[h]=l[l.length-1],l.pop(),y}return null}function M(l){return l===e.RG16F||l===e.RGBA8?4:l===e.RGBA16F||l===e.RG32F?8:16}function f(l,v,x=null,d=e.RGBA16F){if(!x){const k=b(s,l,v,d);if(k)return k;const w=b(g,l,v,d);if(w)return i.push(w),w}const h=e.createTexture(),y={t:h,w:l,h:v,format:d,scratchBytes:x?0:l*v*M(d)};i.push(y),e.bindTexture(e.TEXTURE_2D,h);const u=d===e.RGBA16F||d===e.RG16F?e.LINEAR:e.NEAREST;e.texParameteri(e.TEXTURE_2D,e.TEXTURE_MIN_FILTER,u),e.texParameteri(e.TEXTURE_2D,e.TEXTURE_MAG_FILTER,u),e.texParameteri(e.TEXTURE_2D,e.TEXTURE_WRAP_S,e.CLAMP_TO_EDGE),e.texParameteri(e.TEXTURE_2D,e.TEXTURE_WRAP_T,e.CLAMP_TO_EDGE);const A=d===e.RG16F||d===e.RG32F,_=d===e.RGBA8?e.UNSIGNED_BYTE:d===e.RGBA16F||d===e.RG16F?e.HALF_FLOAT:e.FLOAT;return e.texImage2D(e.TEXTURE_2D,0,d,l,v,0,A?e.RG:e.RGBA,_,x),y}function E(l){e.bindFramebuffer(e.FRAMEBUFFER,n),e.framebufferTexture2D(e.FRAMEBUFFER,e.COLOR_ATTACHMENT0,e.TEXTURE_2D,null,0),e.bindFramebuffer(e.FRAMEBUFFER,null),S();let v=l?Bn:0;for(const x of i)x.scratchBytes&&x.scratchBytes<=v?(g.push(x),v-=x.scratchBytes):e.deleteTexture(x.t);i.length=s.length=0,g.length&&(L=setTimeout(S,Cn))}function m(l,v,x){const{p:d,uniforms:h}=o[l];e.useProgram(d);let y=0;for(const[u,A]of Object.entries(x)){const _=h[u];if(_)switch(_.type){case e.SAMPLER_2D:e.activeTexture(e.TEXTURE0+y),e.bindTexture(e.TEXTURE_2D,A.t),e.uniform1i(_.loc,y++);break;case e.FLOAT:e.uniform1f(_.loc,A);break;case e.FLOAT_VEC2:e.uniform2fv(_.loc,A);break;case e.FLOAT_VEC3:e.uniform3fv(_.loc,A);break;case e.FLOAT_VEC4:e.uniform4fv(_.loc,A);break;case e.INT:e.uniform1i(_.loc,A);break;case e.BOOL:e.uniform1i(_.loc,A?1:0);break;case e.INT_VEC2:e.uniform2iv(_.loc,A);break;case e.UNSIGNED_INT:e.uniform1ui(_.loc,A);break;case e.FLOAT_MAT3:e.uniformMatrix3fv(_.loc,!1,A);break}}v?(e.bindFramebuffer(e.FRAMEBUFFER,n),e.framebufferTexture2D(e.FRAMEBUFFER,e.COLOR_ATTACHMENT0,e.TEXTURE_2D,v.t,0),e.viewport(0,0,v.w,v.h)):(e.bindFramebuffer(e.FRAMEBUFFER,null),e.viewport(0,0,t.width,t.height)),e.drawArrays(e.TRIANGLES,0,3)}function O(l,v,x=0,d=l.w,h=e.RGBA16F){const y=ge(v),u=f(d,l.h,null,h),A=f(d,l.h,null,h),_=h===e.RG16F||h===e.RG32F?"boxLocal":x?"boxCrop":"box";let k=l;for(let w=0;w<3;w++)m(w===0?_:"box",u,{uTex:k,uDir:[1,0],uR:y,uX0:x}),m("box",A,{uTex:u,uDir:[0,1],uR:y}),k=A;return s.push(u),A}function I(l,v,x,d){let h=f(Math.ceil(v/V),Math.ceil(x/V),null,e.RGBA32F);for(m(l,h,d);h.w>1||h.h>1;){const y=f(Math.ceil(h.w/V),Math.ceil(h.h/V),null,e.RGBA32F);m("sum",y,{uTex:h}),s.push(h),h=y}return h}function X(l,v,x,{scale:d=1,seed:h=1,frost:y=null}={}){if(a||e.isContextLost())return null;const u=Sn(l,v,x,d),{w:A,h:_,rw:k,rh:w,frame:P,ex:ie}=u,[Un,Xn]=xn(h);let Q=null,J=null,Le=!1;try{t.width=A,t.height=_;const Re=f(l.w,l.h,new Uint8Array(l.data.buffer,l.data.byteOffset,l.data.length),e.RGBA8),xt=[u.rect[0],u.rect[1]],At={uEx:[ie.lo,ie.mid,ie.hi,ie.M],uTint:u.tintLab,uS3:u.s3,uYcap:u.ycap},se=f(k,w);m("grade",se,{...At,uSrc:Re,uOrigin:xt});const _t=O(se,u.local,0,k,e.RG16F),Oe=f(k,w);m("detail",Oe,{...At,uGlab:se,uBase:_t}),s.push(_t,se);const le=P?[P.x,P.y,P.w,P.h]:[0,0,1,1],Et=u.cols?f(A,1,u.cols,e.RGBA32F):f(1,1,new Float32Array(4),e.RGBA32F),Kn=u.closed?[u.closed.ox,u.closed.oy,u.closed.k]:[0,0,1],fe=f(A,_);m("layout",fe,{uGraded:Oe,uCols:Et,uFramed:!!P,uFrame:le,uClosed:Kn}),s.push(Oe);const ee=O(fe,u.lens),me=u.cover?Math.max(0,Math.ceil(P.x-.5)-3*ge(u.softer)):0,Te=u.cover&&me<A?O(fe,u.softer,me,A-me):ee,zn=Math.max(1,Math.ceil(A/4)),Wn=Math.max(1,Math.ceil(_/4)),Se=f(zn,Wn);m("quarter",Se,{uTex:ee});const dt=O(Se,Math.max(1,u.bloomRadius/4));s.push(fe,Se);const he=f(A,_);m("mix",he,{uLensed:ee,uSofter:Te,uBloom:dt,uSoftX:me,uCols:Et,uFramed:!!P,uCover:u.cover,uFrame:le,uCorner:u.corner,uPool:u.pool?[u.pool.cy,u.pool.span]:[0,1],uBar:u.closed?[u.closed.cx,u.closed.radius]:[0,1],uW:A,uH:_}),s.push(ee,dt),Te!==ee&&s.push(Te);const xe=Math.min(A,u.measureTo),vt={uSumC:I("measureC",xe,_,{uLab:he,uMeasureTo:xe}),uS3:u.s3,uYcap:u.ycap},Yn=I("measureYP",xe,_,{...vt,uLab:he,uMeasureTo:xe});let Mt=Re;if(u.seam){const T=f(u.seam.ew,w);m("raw",T,{uSrc:Re,uOrigin:xt}),Mt=O(T,u.seam.soft),s.push(T)}const Fe={...vt,uLab:he,uSumYP:Yn,uEdge:Mt,uScale:u.scale,uPx:u.px,uSeam:!!u.seam,uSeamX:u.seam?[u.seam.x0,u.seam.x1]:[0,0],uFrame:le,uRw:k,uW:A,uH:_};m("haze",null,{...Fe,uKey:Un});let Ce;if(P&&!u.immersive){const T=Math.min(A-1,Math.ceil(P.x)),F=A-T,j=new Uint8Array(F*_*4);e.readPixels(T,0,F,_,e.RGBA,e.UNSIGNED_BYTE,j),Ce=re({data:j,w:F,h:_},[0,0,F,_],!0)}else Ce=re(l,u.shown);Q=t.transferToImageBitmap();let yt=null,Be=null;if(y){const T=Math.ceil(A/2),F=Math.ceil(_/2),j=y.sigma/2,we=f(T,F);m("half",we,{...Fe,uLit:!1,uHalfX:0});const gt=O(we,j);s.push(we);let pt=gt,Ae=0,Ge=0,Ie=0;if(u.seam&&u.seam.x0<u.seam.x1){const B=3*ge(j);Ge=Math.max(0,Math.floor(u.seam.x0/2)-B),Ie=Math.min(T,Math.ceil(u.seam.x1/2)+B),Ae=Math.max(0,Ge-B);const z=Math.min(T,Ie+B),U=f(z-Ae,F);m("half",U,{...Fe,uLit:!0,uHalfX:Ae}),pt=O(U,j),s.push(U)}t.width=T,t.height=F;const H=ct(y.saturate),C=y.edge,D=ct((C==null?void 0:C.saturate)??1),_e=yn.map(B=>Math.min(T-1,Math.floor(T*B))),bt={uFrost:gt,uFrostLit:pt,uLitX:Ae,uLitRange:[Ge,Ie],uSat:[H[0],H[3],H[6],H[1],H[4],H[7],H[2],H[5],H[8]],uBright:y.brightness,uFrame:le,uPx:u.px,uKey:Xn,uW:T,uH:F,uGather:!1,uToneX:_e,uGain:(C==null?void 0:C.gain)??1,uEdgeSat:[D[0],D[3],D[6],D[1],D[4],D[7],D[2],D[5],D[8]],uAlpha:(C==null?void 0:C.alpha)??0,uTint:(C==null?void 0:C.tint)??[0,0,0]};m("frost",null,bt);const Lt=_e.length*F*4;if(!C){const B=new Uint8Array(Lt);_e.forEach((z,U)=>{e.readPixels(z,0,1,F,e.RGBA,e.UNSIGNED_BYTE,B,U*F*4)}),Be=nt(B)}if(J=t.transferToImageBitmap(),C){const B=F+Math.ceil(_e.length*F/T);t.height=B,m("frost",null,{...bt,uGather:!0});const z=new Uint8Array(T*B*4);e.readPixels(0,0,T,B,e.RGBA,e.UNSIGNED_BYTE,z);const U=T*F*4;yt={data:new Uint8ClampedArray(z.buffer,0,U),w:T,h:F},Be=nt(z.subarray(U,U+Lt))}}return e.isContextLost()?null:(Le=!0,{bitmap:Q,frost:J,gather:yt,tone:Be,grey:u.grey,light:Ce})}finally{Le||(Q==null||Q.close(),J==null||J.close()),E(Le),t.width=t.height=1}}return{render:X,context:e}}const be=new OffscreenCanvas(K,K),ce=be.getContext("2d");ce.imageSmoothingQuality="high";const ue=new OffscreenCanvas(K,K).getContext("2d",{willReadFrequently:!0});let Z=null,R=null,p=null,Nn=1;function ft(t){const e=t.displayWidth||t.width,o=t.displayHeight||t.height;if(!e||!o)return;const n=K/Math.max(e,o),a=Math.max(8,Math.round(e*n)),c=Math.max(8,Math.round(o*n));ce.clearRect(0,0,a,c),ce.drawImage(t,0,0,a,c);try{return ue.clearRect(0,0,a,c),ue.drawImage(be,0,0,a,c,0,0,a,c),{data:ue.getImageData(0,0,a,c).data,w:a,h:c}}catch{return be.width=K,ue.canvas.width=K,ce.imageSmoothingQuality="high",null}}const mt=(t,e)=>({top:Math.max(t.top,e.top),bottom:Math.max(t.bottom,e.bottom)}),Hn={top:1,bottom:1};function Dn(t,e,o){if(!Z)return null;try{return Z.render(t,e.geo,e.tint,o)}catch(n){return console.warn("haze: GPU render failed.",n),Z=!1,null}}function ht(t,e,o=null,n=void 0){var s;const a=performance.now(),c=e??Fn(t.tint),r=Dn(c,t,{scale:t.scale,seed:Nn++,frost:t.frost??null});if(!r)return;const i=e?o?mt(o,r.light):r.light:Hn;postMessage({type:"haze",seq:t.seq,key:t.key,fade:t.fade,bitmap:r.bitmap,frost:r.frost,gather:r.gather,tone:r.tone,grey:r.grey,light:i,distance:n,gpu:!0,ms:performance.now()-a},[r.bitmap,r.frost,(s=r.gather)==null?void 0:s.data.buffer].filter(Boolean))}onmessage=({data:t})=>{var e;switch(t.type){case"init":{try{Z=Pn()??!1}catch(o){console.warn("haze: WebGL2 unavailable.",o),Z=!1}postMessage({type:"ready"});break}case"render":{if(t.source!==void 0){const o=t.source?ft(t.source):null;if((e=t.source)==null||e.close(),o===void 0)break;if(o&&t.video&&!t.allowBlank&&En(o)){postMessage({type:"blank",seq:t.seq});break}(R==null?void 0:R.key)!==t.key&&(p=null),R={key:t.key,src:o}}if((R==null?void 0:R.key)!==t.key)break;ht(t,R.src,(p==null?void 0:p.key)===t.key?p.light:null);break}case"sample":{const o=(R==null?void 0:R.key)===t.key&&R.src?ft(t.frame):null;if(t.frame.close(),!o)break;const n=re(o,ne(o,t.geo).shown);(p==null?void 0:p.key)!==t.key&&(p={key:t.key,frames:[R.src],light:re(R.src,ne(R.src,t.geo).shown)});const a=p.light;p.frames.push(o),p.light=mt(a,n),(p.light.top>a.top+.02||p.light.bottom>a.bottom+.02)&&postMessage({type:"light",key:t.key,light:p.light});break}case"dropLoop":(p==null?void 0:p.key)===t.key&&(p=null);break;case"settle":{if(!p||p.key!==t.key||(R==null?void 0:R.key)!==t.key){postMessage({type:"done",seq:t.seq,key:t.key,light:null});break}const{frames:o,light:n}=p;p=null;const a=o.map(i=>bn(i,ne(i,t.geo).rect)),c=Ln(a),r=c===0?0:rt(a[c],a[0]);r>Rn?(R={key:t.key,src:o[c]},ht(t,R.src,n,r)):postMessage({type:"done",seq:t.seq,key:t.key,light:n,distance:r});break}}}})();
