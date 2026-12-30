
// Rust packs the state latched by each primitive into a 40-word record.
struct Draw {
    Triangle tri;
    uint flags, test, blend, mask, zmask, tex, palette, stride, format;
    uint clampLo, clampHi, su, sv, first, last, fog, distant, reserved;
};

inline uint wrapCoord(int v,uint mode,uint size,uint region) {
    int lo=region&1023,hi=(region>>10)&1023;
    switch(mode&3) {
    case 0:return uint(v)&(size-1);
    case 1:return uint(clamp(v,0,int(size-1)));
    case 2:return uint(min(max(v,lo),hi));
    default:return (uint(v)&uint(lo))|uint(hi);
    }
}

inline uint4 fetchPixel(device const uint *ram, uint len, device const Draw &d, uint x,uint y) {
    uint pos=y*d.stride+x;
    uint format=d.format&63;
    if (format<=1) {
        uint at=d.tex+pos*4;
        uint4 c=at+4<=len ? uint4(as_type<uchar4>(ram[at/4])) : uint4(0);
        if (format==1 || !(d.flags&8192)) c.a=128;
        return c;
    }
    bool four=format==20 || format==36 || format==44;
    uint at=pos, shift=0;
    if ((d.flags&2048) && (format==19 || format==20)) {
        uint pitch=max(128u,d.stride)/2;
        uint page=(y>>(four?7:6))*(pitch/64)+(x>>7);
        uint bx=four?(y>>4)&7:(x>>4)&7;
        uint by=four?(x>>5)&3:(y>>4)&3;
        uint col=(y>>2)&3;
        uint wx=(x&7)^(((y>>1^col)&1)<<2);
        uint wy=col*2+(y&1);
        uint word=(page/(pitch/64)*32+by*8+wy)*pitch+page%(pitch/64)*64+bx*8+wx;
        at=4*word+(four?(x>>3)&3:((x>>3)&1)*2+((y>>1)&1));
        shift=four?((y>>1)&1)*4:0;
    } else if (format==20) {
        at=pos/2;shift=(pos&1)*4;
    } else if(format!=19) {
        at=pos*4+3;shift=format==44?4:0;
    }
    at+=d.tex;
    uint i=at<len ? ((device const uchar*)ram)[at] : 0;
    if(four) i=((i>>shift)&15)+(d.format>>8)*16;
    if(d.flags&1024) i=(i&~24u)|((i&8)<<1)|((i&16)>>1);
    at=d.palette+i*4;
    return at+4<=len?uint4(as_type<uchar4>(ram[at/4])):uint4(0);
}

inline int4 filtered(device const uint *ram,uint len,device const Draw &d,int2 uv) {
    bool linear=d.flags&512;
    int2 v=linear?uv>>4:uv;
    uint su=linear?d.su>>4:d.su,sv=linear?d.sv>>4:d.sv;
    uint mx=d.clampLo,my=mx>>2,rx=mx>>4,ry=(mx>>24)|(d.clampHi<<8);
    uint x=wrapCoord(v.x,mx,su,rx),y=wrapCoord(v.y,my,sv,ry);
    uint4 a=fetchPixel(ram,len,d,x,y);
    if(!linear || !((uv.x|uv.y)&15))return int4(a);
    uint r=wrapCoord(v.x+1,mx,su,rx),b=wrapCoord(v.y+1,my,sv,ry);
    uint fx=uv.x&15,fy=uv.y&15;
    uint4 left=a*(16-fy)+fetchPixel(ram,len,d,x,b)*fy;
    uint4 right=fetchPixel(ram,len,d,r,y)*(16-fy)+fetchPixel(ram,len,d,r,b)*fy;
    return int4((left*(16-fx)+right*fx)>>8);
}

inline uint quotient(ulong n,uint area) {
    uint q=uint(float(n)/float(area));
    ulong product=ulong(q)*area;
    return q-uint(product>n)+uint(product+area<=n);
}
inline bool alphaPass(int a,uint test) {
    if(!(test&1) || (test&0x3000))return true;
    int ref=(test>>4)&255;
    switch((test>>1)&7) {
    case 0:return false;
    case 1:return true;
    case 2:return a<ref;
    case 3:return a<=ref;
    case 4:return a==ref;
    case 5:return a>=ref;
    case 6:return a>ref;
    default:return a!=ref;
    }
}
inline int fixedCoord(long sum,uint area) {
    long q=sum/long(area);
    return int(q-long(sum<0 && q*long(area)!=sum));
}
kernel void stream_triangles(device uint *ram [[buffer(0)]],
                     device uint *depths [[buffer(1)]],
                     constant uint *p [[buffer(2)]],
                     device const Draw *draws [[buffer(3)]],
                     device const uint *tiles [[buffer(4)]],
                     device packed_uchar3 *rgb [[buffer(5)]],
                     device atomic_uint *dirty [[buffer(6)]],
                     uint2 xy [[thread_position_in_grid]]) {
    if(xy.x>=p[0] || xy.y>=p[1])return;
    uint tile=xy.y/8*((p[0]+7)/8)+xy.x/8;
    uint first=tiles[tile],end=tiles[tile+1];
    if(first==end)return;
    int2 pos=int2(xy)*16+int2(p[2],p[3]);
    uint at=xy.y*p[6]+xy.x;
    uint dst=0,z=0;
    int3 outColor=0;
    bool touched=false,covered=false;
    for(uint i=first;i<end;++i) {
        device const Draw &d=draws[tiles[i]];
        if(xy.x<(d.first&65535) || xy.y<(d.first>>16) || xy.x>(d.last&65535) || xy.y>(d.last>>16))continue;
        Vertex a=d.tri.a,b=d.tri.b,c=d.tri.c;
        int3 w=int3(edge(b,c,pos),edge(c,a,pos),edge(a,b,pos));
        if(any(w<0))continue;
        // Only covered pixels are guaranteed to be inside both allocations.
        if(!covered) {
            dst=ram[p[7]+at];
            z=depths[p[8]+at];
            covered=true;
        }
        uint area=d.tri.area;
        uint depth=a.z;
        if(a.z!=b.z || a.z!=c.z) depth=quotient(ulong(w.x)*a.z+ulong(w.y)*b.z+ulong(w.z)*c.z,area);
        depth &= d.zmask;
        uint test=d.test;
        if(test&65536) {
            uint cmp=(test>>17)&3;
            if(!cmp || (cmp==2 && depth<z) || (cmp==3 && depth<=z))continue;
        }
        touched=true;
        int3 old=int3(as_type<uchar4>(dst).rgb);
        outColor=old;
        int4 tex=128;
        if(d.flags&16){
            int2 uv;
            if(d.flags&256){
                long3 weights=long3(w)+8*long3((c.y-b.y)-(c.x-b.x),(a.y-c.y)-(a.x-c.x),(b.y-a.y)-(b.x-a.x));
                long2 sum=weights.x*long2(as_type<int>(a.s),as_type<int>(a.t))
                         +weights.y*long2(as_type<int>(b.s),as_type<int>(b.t))
                         +weights.z*long2(as_type<int>(c.s),as_type<int>(c.t));
                uv=int2(fixedCoord(sum.x,area),fixedCoord(sum.y,area));
                uv=(d.flags&512)?uv-8:uv>>4;
            }else{
                float3 stq=float(w.x)*float3(a.s,a.t,a.q)+float(w.y)*float3(b.s,b.t,b.q)+float(w.z)*float3(c.s,c.t,c.q);
                float2 v=stq.xy/stq.z;
                v+=fma(-v,float2(stq.z),stq.xy)/stq.z;
                uv=int2(floor(v*float2(d.su,d.sv)))-((d.flags&512)?8:0);
            }
            tex=filtered(ram,p[10],d,uv);
        }
        uint4 color=uint4(as_type<uchar4>(a.color));
        if(a.color!=b.color || a.color!=c.color){
            ulong4 n=ulong(w.x)*ulong4(color)+ulong(w.y)*ulong4(as_type<uchar4>(b.color))+ulong(w.z)*ulong4(as_type<uchar4>(c.color));
            color=uint4(float4(n)/float(area));
            ulong4 prod=ulong4(color)*area;
            color-=select(uint4(0),uint4(1),bool4(prod>n));
            color+=select(uint4(0),uint4(1),bool4(prod+area<=n));
        }
        int4 src=min((tex*int4(color))>>7,255);
        if(!alphaPass(src.a,test) || ((d.flags&64) && !src.a && d.blend!=0x81))continue;
        if(d.flags&32){
            uint4 f=uint4(as_type<uchar4>(d.fog));
            int fog=int(quotient(ulong(w.x)*f.x+ulong(w.y)*f.y+ulong(w.z)*f.z,area));
            int3 distant=int3(as_type<uchar4>(d.distant).rgb);
            if(fog<255)src.rgb=fog?((src.rgb*fog)>>8)+((distant*(255-fog))>>8):distant;
        }
        if((d.flags&64) && d.blend==0x81){
            src.rgb=clamp(((old-src.rgb)*src.a)>>7,0,255);
        }else if(d.flags&64){
            int3 delta=d.blend==0x48?src.rgb:(d.blend==0x42?-src.rgb:src.rgb-old);
            src.rgb=clamp(old+((delta*src.a)>>7),0,255);
        }
        outColor=src.rgb;
        dst=(dst&d.mask)|(as_type<uint>(uchar4(src))&~d.mask);
        if((test&65536) && !(d.flags&4096))z=depth;
    }
    if(touched){
        ram[p[7]+at]=dst;
        depths[p[8]+at]=z;
        rgb[xy.y*p[9]+xy.x]=packed_uchar3(uchar3(outColor));
    }
    if(simd_any(covered)&&simd_is_first())atomic_store_explicit(dirty,1u,memory_order_relaxed);
}
