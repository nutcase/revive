#import <Metal/Metal.h>
#import <mach/mach_time.h>

// A worker owns one queue and reuses staging memory. No guest pointers
// escape either call, including on command buffer failure.
@interface ReviveGS : NSObject
@property(nonatomic, strong) id<MTLCommandBuffer> pending;
@property(nonatomic) uint64_t waitTicks, waits;
@property(nonatomic, strong) id<MTLCommandQueue> queue;
@property(nonatomic, strong) id<MTLComputePipelineState> pipeline, triangles, indexed;
@property(nonatomic, strong) id<MTLBuffer> input, output, target, vertices, tiles;
@end
@implementation ReviveGS
@end

void *revive_gs_create(const char *source) {
    @autoreleasepool {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (!device) return NULL;
        NSError *error = nil;
        MTLCompileOptions *options = [MTLCompileOptions new];
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 150000
        if (@available(macOS 15.0, *)) {
            options.mathMode = MTLMathModeSafe;
            options.mathFloatingPointFunctions = MTLMathFloatingPointFunctionsPrecise;
        } else
#endif
        {
            // The legacy property is the only option on macOS 14 and earlier.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
            options.fastMathEnabled = NO;
#pragma clang diagnostic pop
        }
        id<MTLLibrary> library = [device newLibraryWithSource:@(source) options:options error:&error];
        id<MTLFunction> fn = [library newFunctionWithName:@"sprite"];
        ReviveGS *gs = [ReviveGS new];
        if (fn) gs.pipeline = [device newComputePipelineStateWithFunction:fn error:&error];
        MTLFunctionConstantValues *values = [MTLFunctionConstantValues new];
        for (int i=0; i<2; ++i) {
            bool indexed = i != 0;
            [values setConstantValue:&indexed type:MTLDataTypeBool atIndex:0];
            fn = [library newFunctionWithName:@"triangles" constantValues:values error:&error];
            if (!fn) break;
            id<MTLComputePipelineState> pipeline = [device newComputePipelineStateWithFunction:fn error:&error];
            if (indexed) gs.indexed = pipeline;
            else gs.triangles = pipeline;
        }
        gs.queue = [device newCommandQueue];
        if (!gs.indexed || !gs.triangles || !gs.pipeline || !gs.queue) {
            NSLog(@"PS2 Metal initialization failed: %@", error);
            return NULL;
        }
        return (__bridge_retained void *)gs;
    }
}

void revive_gs_destroy(void *handle) {
    ReviveGS *gs = CFBridgingRelease(handle);
    if (getenv("REVIVE_PS2_METAL_STATS")) {
        mach_timebase_info_data_t info;
        mach_timebase_info(&info);
        fprintf(stderr, "PS2 Metal waits: %llu, %.3f ms total\n", gs.waits,
                gs.waitTicks * (double)info.numer / info.denom / 1e6);
    }
}

bool revive_gs_submit(void *handle, const uint8_t *src, size_t bytes, const uint8_t *dst,
                      const uint32_t *params, const uint32_t *target,
                      const uint32_t *tiles, const uint32_t *vertices, const uint32_t *batch,
                      const uint8_t *palette) {
    @autoreleasepool {
        ReviveGS *gs = (__bridge ReviveGS *)handle;
        if (gs.pending) return false;
        uint32_t w = params[0], h = params[1];
        size_t stride = params[2] * 4, count = (size_t)w * h;
        id<MTLDevice> device = gs.queue.device;
        if (gs.input.length < bytes)
            gs.input = [device newBufferWithLength:bytes options:MTLResourceStorageModeShared];
        if (!gs.input) return false;
        memcpy(gs.input.contents, src, bytes);
        id<MTLCommandBuffer> cmd = [gs.queue commandBuffer];
        id<MTLComputeCommandEncoder> enc;
        if (count) {
            if (gs.output.length < count * 7)
                gs.output = [device newBufferWithLength:count * 7 options:MTLResourceStorageModeShared];
            if (!gs.output) return false;
            uint8_t *out = gs.output.contents;
            if (params[7])
                for (size_t y = 0; y < h; ++y)
                    memcpy(out + y*w*4, dst + y*stride, w*4);
            enc = [cmd computeCommandEncoder];
            if (!enc) return false;
            [enc setComputePipelineState:gs.pipeline];
            [enc setBuffer:gs.input offset:0 atIndex:0];
            [enc setBuffer:gs.output offset:0 atIndex:1];
            [enc setBytes:params length:9*sizeof(uint32_t) atIndex:2];
            [enc dispatchThreadgroups:MTLSizeMake((w+15)/16, (h+7)/8, 1)
                threadsPerThreadgroup:MTLSizeMake(16, 8, 1)];
            [enc endEncoding];
        }
        size_t targetBytes = (size_t)batch[0]*batch[1]*12;
        if (targetBytes) {
            size_t vertexBytes = (size_t)batch[4]*22*sizeof(uint32_t);
            if (gs.target.length < targetBytes)
                gs.target = [device newBufferWithLength:targetBytes options:MTLResourceStorageModeShared];
            if (gs.vertices.length < vertexBytes)
                gs.vertices = [device newBufferWithLength:vertexBytes options:MTLResourceStorageModeShared];
            size_t tileBytes = ((batch[0]+31)/32)*((batch[1]+15)/16)*8;
            if (gs.tiles.length < tileBytes)
                gs.tiles = [device newBufferWithLength:tileBytes options:MTLResourceStorageModeShared];
            if (!gs.target || !gs.vertices || !gs.tiles) return false;
            memcpy(gs.tiles.contents, tiles, tileBytes);
            memcpy(gs.target.contents, target, targetBytes);
            memcpy(gs.vertices.contents, vertices, vertexBytes);
            // The second encoder reads the masked sprite result directly.
            enc = [cmd computeCommandEncoder];
            if (!enc) return false;
            [enc setComputePipelineState:(count ? gs.triangles : gs.indexed)];
            [enc setBuffer:(count ? gs.output : gs.input) offset:0 atIndex:0];
            [enc setBytes:palette length:1024 atIndex:5];
            [enc setBuffer:gs.target offset:0 atIndex:1];
            [enc setBytes:batch length:15*sizeof(uint32_t) atIndex:2];
            [enc setBuffer:gs.tiles offset:0 atIndex:4];
            [enc setBuffer:gs.vertices offset:0 atIndex:3];
            [enc dispatchThreadgroups:MTLSizeMake((batch[0]+15)/16, (batch[1]+7)/8, 1)
                threadsPerThreadgroup:MTLSizeMake(16, 8, 1)];
            [enc endEncoding];
        }
        gs.pending = cmd;
        [cmd commit];
        return true;
    }
}

bool revive_gs_collect(void *handle, uint8_t *dst, uint8_t *rgb, const uint32_t *params,
                       uint32_t *target, size_t targetBytes) {
    @autoreleasepool {
        ReviveGS *gs = (__bridge ReviveGS *)handle;
        id<MTLCommandBuffer> cmd = gs.pending;
        if (!cmd || targetBytes > gs.target.length) return false;
        gs.pending = nil;
        uint32_t w = params[0], h = params[1];
        size_t stride = params[2] * 4, pitch = params[3] * 3;
        size_t count = (size_t)w * h;
        uint8_t *out = gs.output.contents;
        if (cmd.status < MTLCommandBufferStatusCompleted) {
            uint64_t start = mach_absolute_time();
            [cmd waitUntilCompleted];
            gs.waitTicks += mach_absolute_time() - start;
            gs.waits++;
        }
        if (cmd.status != MTLCommandBufferStatusCompleted) return false;
        if (targetBytes) memcpy(target, gs.target.contents, targetBytes);
        for (size_t y = 0; y < h; ++y) {
            memcpy(dst + y*stride, out + y*w*4, w*4);
            memcpy(rgb + y*pitch, out + count*4 + y*w*3, w*3);
        }
        return true;
    }
}
