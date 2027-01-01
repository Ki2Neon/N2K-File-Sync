#import <Photos/Photos.h>
#import <Foundation/Foundation.h>
#import <string.h>

static NSDictionary *Failure(NSString *message) {
    return @{@"error":message ?: @"写真ライブラリを開けない"};
}

static NSDictionary *Describe(PHAsset *item, PHAssetResource *resource, NSUInteger index, NSUInteger count) {
    return @{@"id":item.localIdentifier, @"index":@(index), @"name":resource.originalFilename,
             @"modified":@((int64_t)(item.modificationDate.timeIntervalSince1970 * 1000.0)), @"count":@(count)};
}

static PHAsset *Current(NSDictionary *entry, PHAssetResource **result) {
    PHAsset *asset = [PHAsset fetchAssetsWithLocalIdentifiers:@[entry[@"id"]] options:nil].firstObject;
    if (!asset) return nil;
    NSArray *resources = [PHAssetResource assetResourcesForAsset:asset];
    NSUInteger index = [entry[@"index"] unsignedIntegerValue];
    if (index >= resources.count) return nil;
    PHAssetResource *file = resources[index];
    if (![Describe(asset,file,index,resources.count) isEqualToDictionary:entry]) return nil;
    if (result) *result = file;
    return asset;
}

// Never initiate an iCloud download. A missing local original, a slow
// provider, or a full scratch volume is reported as pending for another pass.
static NSError *Export(PHAssetResource *resource, NSURL *url, uint64_t limit, BOOL compare) {
    PHAssetResourceRequestOptions *options = [PHAssetResourceRequestOptions new];
    options.networkAccessAllowed = NO;
    // Rechecking immediately before deletion must not require another
    // video-sized temporary file. Compare the staged copy as bytes arrive.
    NSStream *stream = compare ? (NSStream *)[NSInputStream inputStreamWithURL:url]
                               : (NSStream *)[NSOutputStream outputStreamWithURL:url append:NO];
    if (!stream) return [NSError errorWithDomain:NSCocoaErrorDomain code:NSFileReadUnknownError userInfo:nil];
    [stream open];
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block NSError *failure;
    __block uint64_t total = 0;
    NSError *deferred = [NSError errorWithDomain:@"io.n2k.sync" code:1
                         userInfo:@{NSLocalizedDescriptionKey:@"端末上の原本・空き容量を確認"}];
    NSError *tooLarge = [NSError errorWithDomain:@"io.n2k.photos.limit" code:1 userInfo:nil];
    PHAssetResourceManager *manager = PHAssetResourceManager.defaultManager;
    PHAssetResourceDataRequestID token =
        [manager requestDataForAssetResource:resource options:options dataReceivedHandler:^(NSData *chunk) {
            @synchronized (stream) {
                if (failure) return;
                if (chunk.length > limit-total) {
                    failure = tooLarge;
                    dispatch_semaphore_signal(done);
                    return;
                }
                const uint8_t *p = chunk.bytes;
                NSUInteger left = chunk.length;
                while (left) {
                    NSInteger n;
                    if (compare) {
                        uint8_t buffer[16384];
                        n = [(NSInputStream *)stream read:buffer maxLength:MIN(left,sizeof(buffer))];
                        if (n > 0 && memcmp(p, buffer, (size_t)n) != 0) n = -1;
                    } else {
                        n = [(NSOutputStream *)stream write:p maxLength:left];
                    }
                    if (n <= 0) {
                        failure = stream.streamError ?: deferred;
                        dispatch_semaphore_signal(done);
                        return;
                    }
                    p += n;
                    left -= (NSUInteger)n;
                }
                total += chunk.length;
            }
        } completionHandler:^(NSError *error) {
            @synchronized (stream) { if (!failure) failure = error; }
            dispatch_semaphore_signal(done);
        }];
    // Give a large local video time to stream, while bounding both stalls
    // and the total time spent on any single resource.
    uint64_t previous = 0;
    for (NSUInteger i = 0; i < 30; ++i) {
        if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_SEC)) == 0) break;
        @synchronized (stream) {
            if (failure) break;
            if (previous == total || i == 29) {failure = deferred; break;}
            previous = total;
        }
    }
    NSError *result;
    @synchronized (stream) {
        [stream close];
        if (!failure && (!total || (compare && total != limit))) failure = deferred;
        result = failure;
    }
    if (result) [manager cancelDataRequest:token];
    return result;
}

// Called only on a Rust transfer/preview worker, never the main queue.
NSDictionary *N2KPhotos(NSDictionary *request) {
    PHAuthorizationStatus status = [PHPhotoLibrary authorizationStatusForAccessLevel:PHAccessLevelReadWrite];
    if (status != PHAuthorizationStatusAuthorized && status != PHAuthorizationStatusLimited)
        return Failure(@"写真へのアクセスを許可し直す");
    NSString *op = request[@"op"];
    if ([op isEqualToString:@"photos"]) {
        NSMutableArray *items = [NSMutableArray new];
        PHFetchOptions *options = [PHFetchOptions new];
        options.predicate = [NSPredicate predicateWithFormat:@"mediaType == %d OR mediaType == %d",
                            PHAssetMediaTypeImage, PHAssetMediaTypeVideo];
        PHFetchResult<PHAsset *> *assets = [PHAsset fetchAssetsWithOptions:options];
        for (PHAsset *asset in assets) @autoreleasepool {
            NSArray<PHAssetResource *> *resources = [PHAssetResource assetResourcesForAsset:asset];
            if (!resources.count) return Failure(@"写真の原本を取得できない");
            for (NSUInteger i=0;i<resources.count;i++) {
                if (items.count >= 150000) return Failure(@"写真の件数が多すぎる。許可する写真を絞り込む");
                [items addObject:Describe(asset, resources[i], i, resources.count)];
            }
        }
        NSDictionary *disk = [NSFileManager.defaultManager attributesOfFileSystemForPath:NSTemporaryDirectory() error:nil];
        return @{@"items":items, @"free":disk[NSFileSystemFreeSize] ?: @0};
    }
    if (NSThread.isMainThread) return Failure(@"写真の処理はバックグラウンドで実行する");
    NSDictionary *entry = request[@"resource"];
    PHAssetResource *resource = nil;
    PHAsset *asset = Current(entry,&resource);
    if (!asset) return Failure(@"写真が変更された。次の同期で再確認する");
    NSString *path = request[@"path"];
    NSFileManager *manager = NSFileManager.defaultManager;
    if ([op isEqualToString:@"export"]) {
        NSError *error = Export(resource,[NSURL fileURLWithPath:path], [request[@"limit"] unsignedLongLongValue], NO);
        if ([error.domain isEqualToString:@"io.n2k.photos.limit"]) return @{@"limitReached":@YES};
        if (error) return Failure(error.localizedDescription);
        if (!Current(entry,NULL)) return Failure(@"取得中に写真が変更された");
        if (asset.modificationDate && ![manager setAttributes:@{NSFileModificationDate:asset.modificationDate}
                                             ofItemAtPath:path error:&error]) return Failure(error.localizedDescription);
        return @{};
    }
    if (![op isEqualToString:@"deletePhoto"] || [entry[@"count"] unsignedIntegerValue]!=1 ||
        (resource.type != PHAssetResourceTypePhoto && resource.type != PHAssetResourceTypeVideo) ||
        ![asset canPerformEditOperation:PHAssetEditOperationDelete])
        return Failure(@"複数の原本または編集情報を持つ写真は残す");

    // Re-fetch and compare to the immutable export already checked against
    // every authenticated receipt. An edit or permission loss cancels removal.
    NSError *error = Export(resource,[NSURL fileURLWithPath:path], [request[@"limit"] unsignedLongLongValue], YES);
    if (error || !Current(entry,NULL)) return Failure(@"原本が変更されたため削除を中止した");
    __block BOOL submitted = NO;
    // PhotoKit presents its own system confirmation. Rejection never reports
    // freed bytes and never deletes another representation of the asset.
    BOOL removed = [PHPhotoLibrary.sharedPhotoLibrary performChangesAndWait:^{
        PHAsset *live = Current(entry,NULL);
        if (live) {
            [PHAssetChangeRequest deleteAssets:@[live]];
            submitted = YES;
        }
    } error:&error];
    if (!removed || !submitted) return Failure(error.localizedDescription ?: @"写真の削除を許可しなかった");
    return @{};
}
