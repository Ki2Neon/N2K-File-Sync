#import <Photos/Photos.h>
#import <Foundation/Foundation.h>

static NSDictionary *Failure(NSString *message) {
    return @{@"error":message ?: @"写真ライブラリを開けない"};
}

static NSDictionary *Describe(PHAsset *item, PHAssetResource *resource, NSUInteger index, NSUInteger count) {
    return @{@"id":item.localIdentifier, @"index":@(index), @"name":resource.originalFilename,
             @"modified":@(item.modificationDate.timeIntervalSince1970), @"count":@(count)};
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

static NSError *Export(PHAssetResource *resource, NSURL *url) {
    PHAssetResourceRequestOptions *options = [PHAssetResourceRequestOptions new];
    options.networkAccessAllowed = YES;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block NSError *failure;
    [PHAssetResourceManager.defaultManager writeDataForAssetResource:resource toFile:url options:options completionHandler:^(NSError *error) {
        failure = error;
        dispatch_semaphore_signal(done);
    }];
    dispatch_semaphore_wait(done, DISPATCH_TIME_FOREVER);
    return failure;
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
        return @{@"items":items};
    }
    if (NSThread.isMainThread) return Failure(@"写真の処理はバックグラウンドで実行する");
    NSDictionary *entry = request[@"resource"];
    PHAssetResource *resource = nil;
    PHAsset *asset = Current(entry,&resource);
    if (!asset) return Failure(@"写真が変更された。次の同期で再確認する");
    NSString *path = request[@"path"];
    NSFileManager *manager = NSFileManager.defaultManager;
    if ([op isEqualToString:@"export"]) {
        NSError *error = Export(resource,[NSURL fileURLWithPath:path]);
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
    NSString *fresh = [NSTemporaryDirectory() stringByAppendingPathComponent:NSUUID.UUID.UUIDString];
    NSError *error = Export(resource,[NSURL fileURLWithPath:fresh]);
    BOOL matches = !error && [manager contentsEqualAtPath:path andPath:fresh];
    [manager removeItemAtPath:fresh error:nil];
    if (!matches || !Current(entry,NULL)) return Failure(@"原本が変更されたため削除を中止した");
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
