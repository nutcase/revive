#import <Metal/Metal.h>
#import <mach/mach_time.h>

// Each Graphics owns its surfaces, including across worker handoffs.
// Only the command queue and small command buffers are thread-local.
@interface ReviveGS : NSObject
@property(nonatomic, strong) id<MTLCommandBuffer> pending;
@property(nonatomic) uint64_t waitTicks, waits, promoted, commands;
@property(nonatomic, strong) id<MTLCommandQueue> queue;
@property(nonatomic, strong) id<MTLComputePipelineState> pipeline, triangles, indexed;
@property(nonatomic, strong) id<MTLBuffer> dirty, vertices, tiles;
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
        gs.dirty = [device newBufferWithLength:4 options:MTLResourceStorageModeShared];
        if (!gs.dirty || !gs.indexed || !gs.triangles || !gs.pipeline || !gs.queue) {
            NSLog(@"PS2 Metal initialization failed: %@", error);
            return NULL;
        }
        return (__bridge_retained void *)gs;
    }
}

void revive_gs_destroy(void *handle) {
    ReviveGS *gs = CFBridgingRelease(handle);
    if (getenv("REVIVE_PS2_METAL_STATS")) {
        fprintf(stderr,"PS2 Metal initial surface copies: %llu bytes, command data: %llu bytes\n",gs.promoted,gs.commands);
        mach_timebase_info_data_t info;
        mach_timebase_info(&info);
        fprintf(stderr, "PS2 Metal waits: %llu, %.3f ms total\n", gs.waits,
                gs.waitTicks * (double)info.numer / info.denom / 1e6);
    }
}

void *revive_gs_alloc(void *handle, size_t capacity, const void *src, size_t len,
                      void **contents) {
    @autoreleasepool {
        ReviveGS *gs = (__bridge ReviveGS *)handle;
        id<MTLBuffer> buf = [gs.queue.device newBufferWithLength:capacity
                                                       options:MTLResourceStorageModeShared];
        if (!buf || len > capacity) return NULL;
        *contents = buf.contents;
        if (len) memcpy(*contents, src, len);
        gs.promoted += len;
        return (__bridge_retained void *)buf;
    }
}

void revive_gs_free(void *buffer) {
    CFBridgingRelease(buffer);
}

bool revive_gs_submit(void *handle, void *ram, void *depth, void *pixels,
                      const uint32_t *params, const uint32_t *tiles,
                      const uint32_t *vertices, const uint32_t *batch) {
    @autoreleasepool {
        ReviveGS *gs = (__bridge ReviveGS *)handle;
        if (gs.pending) return false;
        id<MTLBuffer> vram = (__bridge id<MTLBuffer>)ram;
        id<MTLBuffer> zbuf = (__bridge id<MTLBuffer>)depth;
        id<MTLBuffer> rgb = (__bridge id<MTLBuffer>)pixels;
        id<MTLDevice> device = gs.queue.device;
        uint32_t w = params[0], h = params[1];
        *(uint32_t *)gs.dirty.contents = 0;
        id<MTLCommandBuffer> cmd = [gs.queue commandBuffer];
        id<MTLComputeCommandEncoder> enc;
        if (w) {
            gs.commands += 12*sizeof(uint32_t);
            enc = [cmd computeCommandEncoder];
            if (!enc) return false;
            [enc setComputePipelineState:gs.pipeline];
            [enc setBuffer:vram offset:0 atIndex:0];
            [enc setBuffer:rgb offset:0 atIndex:1];
            [enc setBytes:params length:12*sizeof(uint32_t) atIndex:2];
            [enc dispatchThreadgroups:MTLSizeMake((w+15)/16, (h+7)/8, 1)
                threadsPerThreadgroup:MTLSizeMake(16, 8, 1)];
            [enc endEncoding];
        }
        if (batch[4]) {
            size_t vertexBytes = (size_t)batch[4]*22*sizeof(uint32_t);
            if (gs.vertices.length < vertexBytes)
                gs.vertices = [device newBufferWithLength:vertexBytes options:MTLResourceStorageModeShared];
            size_t tileBytes = ((batch[0]+31)/32)*((batch[1]+15)/16)*8;
            if (gs.tiles.length < tileBytes)
                gs.tiles = [device newBufferWithLength:tileBytes options:MTLResourceStorageModeShared];
            if (!gs.vertices || !gs.tiles) return false;
            memcpy(gs.tiles.contents, tiles, tileBytes);
            gs.commands += tileBytes + vertexBytes + 22*sizeof(uint32_t);
            memcpy(gs.vertices.contents, vertices, vertexBytes);
            // The second encoder reads the masked sprite result directly.
            enc = [cmd computeCommandEncoder];
            if (!enc) return false;
            [enc setComputePipelineState:(w ? gs.triangles : gs.indexed)];
            [enc setBuffer:vram offset:0 atIndex:0];
            [enc setBuffer:zbuf offset:0 atIndex:1];
            [enc setBuffer:rgb offset:0 atIndex:5];
            [enc setBuffer:gs.dirty offset:0 atIndex:6];
            [enc setBytes:batch length:22*sizeof(uint32_t) atIndex:2];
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

int32_t revive_gs_collect(void *handle) {
    @autoreleasepool {
        ReviveGS *gs = (__bridge ReviveGS *)handle;
        id<MTLCommandBuffer> cmd = gs.pending;
        if (!cmd) return -1;
        gs.pending = nil;
        if (cmd.status < MTLCommandBufferStatusCompleted) {
            uint64_t start = mach_absolute_time();
            [cmd waitUntilCompleted];
            gs.waitTicks += mach_absolute_time() - start;
            gs.waits++;
        }
        if (cmd.status != MTLCommandBufferStatusCompleted) {
            NSLog(@"PS2 Metal execution failed: %@", cmd.error);
            return -1;
        }
        return *(uint32_t *)gs.dirty.contents;
    }
}
