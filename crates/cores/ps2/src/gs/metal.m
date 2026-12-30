#import <Metal/Metal.h>
#import <mach/mach_time.h>
#import <pthread/qos.h>

void revive_gs_sample_qos(void) {
    pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
}

// Each Graphics owns its surfaces, including across worker handoffs.
// Only the command queue and small command buffers are thread-local.
@interface ReviveGS : NSObject
// Only passes with immutable geometry can follow one another without a
// CPU fence. Keep all statuses until collection, including earlier failures.
@property(nonatomic, strong) NSMutableArray<id<MTLCommandBuffer>> *pending;
@property(nonatomic, strong) id<MTLBuffer> ram, depth, rgb;
@property(nonatomic) uint64_t waitTicks, waits, promoted, commands;
@property(nonatomic, strong) id<MTLCommandQueue> queue;
@property(nonatomic, strong) id<MTLComputePipelineState> pipeline, triangles, indexed, stream;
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
        fn = [library newFunctionWithName:@"stream_triangles"];
        if (fn) gs.stream = [device newComputePipelineStateWithFunction:fn error:&error];
        gs.queue = [device newCommandQueue];
        gs.pending = [NSMutableArray arrayWithCapacity:8];
        gs.dirty = [device newBufferWithLength:4 options:MTLResourceStorageModeShared];
        if (!gs.pending || !gs.stream || !gs.dirty || !gs.indexed || !gs.triangles || !gs.pipeline || !gs.queue) {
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

// Immutable for the lifetime of all sample passes. Metal retains this buffer
// independently for every command buffer that references it.
void *revive_gs_geometry(void *handle, const uint32_t *vertices, size_t vertexBytes,
                         const uint32_t *tiles, size_t tileBytes) {
    @autoreleasepool {
        ReviveGS *gs = (__bridge ReviveGS *)handle;
        id<MTLBuffer> buf = [gs.queue.device newBufferWithLength:vertexBytes + tileBytes
                                                       options:MTLResourceStorageModeShared];
        if (!buf) return NULL;
        memcpy(buf.contents, vertices, vertexBytes);
        memcpy((uint8_t *)buf.contents + vertexBytes, tiles, tileBytes);
        gs.commands += vertexBytes + tileBytes;
        return (__bridge_retained void *)buf;
    }
}

bool revive_gs_submit(void *handle, void *ram, void *depth, void *pixels,
                      const uint32_t *params, const uint32_t *tiles,
                      const uint32_t *vertices, const uint32_t *batch, bool stream, void *geometry) {
    @autoreleasepool {
        ReviveGS *gs = (__bridge ReviveGS *)handle;
        bool append = !ram && !depth && !pixels;
        if (append != (gs.pending.count != 0)) return false;
        if (!append && (!ram || !depth || !pixels)) return false;
        if (append && (!geometry || !stream || !gs.ram || gs.pending.count >= 8))
            return false;
        id<MTLBuffer> vram = (__bridge id<MTLBuffer>)ram;
        id<MTLBuffer> zbuf = (__bridge id<MTLBuffer>)depth;
        id<MTLBuffer> rgb = (__bridge id<MTLBuffer>)pixels;
        id<MTLDevice> device = gs.queue.device;
        uint32_t w = params[0], h = params[1];
        if (append) {
            vram = gs.ram;
            zbuf = gs.depth;
            rgb = gs.rgb;
        } else {
            *(uint32_t *)gs.dirty.contents = 0;
        }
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
            size_t vertexBytes = (size_t)batch[4]*(stream ? 40 : 22)*sizeof(uint32_t);
            id<MTLBuffer> shared = (__bridge id<MTLBuffer>)geometry;
            if (shared) {
                if (shared.device != device || shared.length < vertexBytes + (size_t)batch[5]*4)
                    return false;
            } else {
                if (gs.vertices.length < vertexBytes)
                    gs.vertices = [device newBufferWithLength:vertexBytes options:MTLResourceStorageModeShared];
                size_t tileBytes = stream ? (size_t)batch[5]*4 : ((batch[0]+31)/32)*((batch[1]+15)/16)*8;
                if (gs.tiles.length < tileBytes)
                    gs.tiles = [device newBufferWithLength:tileBytes options:MTLResourceStorageModeShared];
                if (!gs.vertices || !gs.tiles) return false;
                memcpy(gs.tiles.contents, tiles, tileBytes);
                gs.commands += tileBytes + vertexBytes;
                memcpy(gs.vertices.contents, vertices, vertexBytes);
            }
            size_t batchBytes = (stream ? 22 : 23)*sizeof(uint32_t);
            gs.commands += batchBytes;
            // The second encoder reads the masked sprite result directly.
            enc = [cmd computeCommandEncoder];
            if (!enc) return false;
            [enc setComputePipelineState:(stream ? gs.stream : (w ? gs.triangles : gs.indexed))];
            [enc setBuffer:vram offset:0 atIndex:0];
            [enc setBuffer:zbuf offset:0 atIndex:1];
            [enc setBuffer:rgb offset:0 atIndex:5];
            [enc setBuffer:gs.dirty offset:0 atIndex:6];
            [enc setBytes:batch length:batchBytes atIndex:2];
            [enc setBuffer:(shared ?: gs.tiles) offset:(shared ? vertexBytes : 0) atIndex:4];
            [enc setBuffer:(shared ?: gs.vertices) offset:0 atIndex:3];
            NSUInteger tw = stream ? 8 : 16;
            [enc dispatchThreadgroups:MTLSizeMake((batch[0]+tw-1)/tw, (batch[1]+7)/8, 1)
                threadsPerThreadgroup:MTLSizeMake(tw, 8, 1)];
            [enc endEncoding];
        }
        if (!append && geometry && stream) {
            gs.ram = vram;
            gs.depth = zbuf;
            gs.rgb = rgb;
        }
        [gs.pending addObject:cmd];
        [cmd commit];
        return true;
    }
}

int32_t revive_gs_collect(void *handle) {
    @autoreleasepool {
        ReviveGS *gs = (__bridge ReviveGS *)handle;
        id<MTLCommandBuffer> cmd = gs.pending.lastObject;
        if (!cmd) return -1;
        // Every pass is committed to the same serial Metal command queue.
        if (cmd.status < MTLCommandBufferStatusCompleted) {
            uint64_t start = mach_absolute_time();
            [cmd waitUntilCompleted];
            gs.waitTicks += mach_absolute_time() - start;
            gs.waits++;
        }
        bool ok = true;
        for (id<MTLCommandBuffer> pass in gs.pending) {
            if (pass.status < MTLCommandBufferStatusCompleted) [pass waitUntilCompleted];
            if (pass.status != MTLCommandBufferStatusCompleted) {
                NSLog(@"PS2 Metal execution failed: %@", pass.error);
                ok = false;
            }
        }
        [gs.pending removeAllObjects];
        gs.ram = nil;
        gs.depth = nil;
        gs.rgb = nil;
        return ok ? (int32_t)*(uint32_t *)gs.dirty.contents : -1;
    }
}
