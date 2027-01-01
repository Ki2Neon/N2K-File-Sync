#import <UIKit/UIKit.h>
#import <AVFoundation/AVFoundation.h>
#import <BackgroundTasks/BackgroundTasks.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>
#import <UserNotifications/UserNotifications.h>
#import <Photos/Photos.h>
#import <stdatomic.h>

extern void n2k_ios_event(const char *);
extern bool n2k_ios_can_copy(uint64_t serial);
extern NSDictionary *N2KPhotos(NSDictionary *request);
static NSString *TaskID;
static BGTask *backgroundTask;
static NSString *taskToken;
static UIBackgroundTaskIdentifier grace;
static void EndGrace(void) {
    if (grace == UIBackgroundTaskInvalid) return;
    [UIApplication.sharedApplication endBackgroundTask:grace];
    grace = UIBackgroundTaskInvalid;
}
static BOOL resident;
static NSInteger seen = -1;
static _Atomic(bool) charging;
static NSMutableDictionary<NSString *, NSURL *> *grants;

static NSDictionary *Failure(NSString *message) {
    return @{@"error": message ?: @"iOS が操作を拒否した"};
}
static void Event(NSDictionary *payload) {
    NSData *json = [NSJSONSerialization dataWithJSONObject:payload options:0 error:nil];
    if (json) n2k_ios_event([[[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding] UTF8String]);
}
static UIViewController *Presenter(void) {
    for (UIScene *scene in UIApplication.sharedApplication.connectedScenes) {
        if (scene.activationState != UISceneActivationStateForegroundActive ||
            ![scene isKindOfClass:UIWindowScene.class]) continue;
        UIWindow *window = ((UIWindowScene *)scene).keyWindow;
        UIViewController *root = window.rootViewController;
        while (root.presentedViewController) root = root.presentedViewController;
        if (root) return root;
    }
    // Tao also supports applications without a scene manifest.
    for (UIWindow *window in UIApplication.sharedApplication.windows) {
        if (window.isKeyWindow) {
            UIViewController *root = window.rootViewController;
            while (root.presentedViewController) root = root.presentedViewController;
            return root;
        }
    }
    return nil;
}
static void Schedule(void) {
    if (!TaskID) return;
    BGTaskScheduler *scheduler = BGTaskScheduler.sharedScheduler;
    [scheduler cancelTaskRequestWithIdentifier:TaskID];
    if (!resident) return;
    BGProcessingTaskRequest *job = [[BGProcessingTaskRequest alloc] initWithIdentifier:TaskID];
    job.requiresExternalPower = NO;
    job.requiresNetworkConnectivity = YES;
    job.earliestBeginDate = [NSDate dateWithTimeIntervalSinceNow:900];
    [scheduler submitTaskRequest:job error:nil];
}

@interface N2KScanner : UIViewController <AVCaptureMetadataOutputObjectsDelegate>
@property(nonatomic,strong) AVCaptureSession *session;
@property(nonatomic,strong) AVCaptureVideoPreviewLayer *preview;
@property(nonatomic,strong) UILabel *instructions;
@property(nonatomic,strong) dispatch_queue_t queue;
@property(nonatomic) NSInteger step;
@end
static N2KScanner *scanner;

@implementation N2KScanner
- (void)viewDidLoad {
    [super viewDidLoad];
    self.view.backgroundColor = UIColor.blackColor;
    self.step = 1;
    self.queue = dispatch_queue_create("io.n2k.scan", DISPATCH_QUEUE_SERIAL);
    UILabel *text = self.instructions = [UILabel new];
    text.text = @"1 / 2   PC の接続用 QR コードを読み取る";
    text.font = [UIFont preferredFontForTextStyle:UIFontTextStyleHeadline];
    text.textAlignment = NSTextAlignmentCenter;
    text.numberOfLines = 0;
    text.backgroundColor = [UIColor colorWithWhite:0 alpha:0.7];
    text.textColor = UIColor.whiteColor;
    [self.view addSubview:text];
    UIButton *close = [UIButton buttonWithType:UIButtonTypeSystem];
    [close setTitle:@"キャンセル" forState:UIControlStateNormal];
    [close setTitleColor:UIColor.whiteColor forState:UIControlStateNormal];
    [close addTarget:self action:@selector(cancel) forControlEvents:UIControlEventTouchUpInside];
    [self.view addSubview:close];
    text.translatesAutoresizingMaskIntoConstraints = NO;
    close.translatesAutoresizingMaskIntoConstraints = NO;
    UILayoutGuide *safe = self.view.safeAreaLayoutGuide;
    [NSLayoutConstraint activateConstraints:@[
        [text.leadingAnchor constraintEqualToAnchor:safe.leadingAnchor],
        [text.trailingAnchor constraintEqualToAnchor:safe.trailingAnchor],
        [text.topAnchor constraintEqualToAnchor:safe.topAnchor],
        [text.heightAnchor constraintGreaterThanOrEqualToConstant:80],
        [close.centerXAnchor constraintEqualToAnchor:safe.centerXAnchor],
        [close.bottomAnchor constraintEqualToAnchor:safe.bottomAnchor constant:-16],
        [close.heightAnchor constraintGreaterThanOrEqualToConstant:48]
    ]];
    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo completionHandler:^(BOOL granted) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (scanner != self) return;
            if (!granted) {
                text.text = @"「設定」で N2K のカメラを許可してから再試行";
                return;
            }
            AVCaptureDevice *camera = [AVCaptureDevice defaultDeviceWithMediaType:AVMediaTypeVideo];
            AVCaptureDeviceInput *input = camera ? [AVCaptureDeviceInput deviceInputWithDevice:camera error:nil] : nil;
            AVCaptureSession *session = self.session = [AVCaptureSession new];
            AVCaptureMetadataOutput *output = [AVCaptureMetadataOutput new];
            if (!input || ![session canAddInput:input]) { text.text = @"カメラを開始できない"; return; }
            [session addInput:input];
            if (![session canAddOutput:output]) { text.text = @"QR コードを読み取れない"; return; }
            [session addOutput:output];
            if (![output.availableMetadataObjectTypes containsObject:AVMetadataObjectTypeQRCode]) {
                text.text = @"QR コードを読み取れない"; return;
            }
            [output setMetadataObjectsDelegate:self queue:dispatch_get_main_queue()];
            output.metadataObjectTypes = @[AVMetadataObjectTypeQRCode];
            self.preview = [AVCaptureVideoPreviewLayer layerWithSession:session];
            self.preview.videoGravity = AVLayerVideoGravityResizeAspectFill;
            self.preview.frame = self.view.bounds;
            [self.view.layer insertSublayer:self.preview atIndex:0];
            dispatch_async(self.queue, ^{[session startRunning];});
        });
    }];
}
- (void)viewDidLayoutSubviews {
    [super viewDidLayoutSubviews];
    self.preview.frame = self.view.bounds;
}
- (void)captureOutput:(AVCaptureOutput *)output didOutputMetadataObjects:(NSArray<__kindof AVMetadataObject *> *)objects fromConnection:(AVCaptureConnection *)connection {
    if (scanner != self || !self.step) return;
    for (AVMetadataMachineReadableCodeObject *code in objects) {
        NSString *payload = code.stringValue;
        if (payload.length > 768 || ![payload hasPrefix:self.step == 1 ? @"N2K1:" : @"N2K2:"]) continue;
        self.instructions.text = self.step == 1 ? @"接続中…" : @"機器を確認中…";
        self.step = 0;
        Event(@{@"op":@"scanned", @"text":payload});
        break;
    }
}
- (void)cancel { Event(@{@"op":@"scanned", @"text":@""}); }
- (void)finish {
    scanner = nil;
    if (self.queue) dispatch_async(self.queue, ^{ [self.session stopRunning]; });
    [self dismissViewControllerAnimated:YES completion:nil];
}
@end

static NSString *Documents(void) {
    return NSSearchPathForDirectoriesInDomains(NSDocumentDirectory, NSUserDomainMask, YES).firstObject.stringByResolvingSymlinksInPath;
}
static BOOL Internal(NSString *path) {
    NSString *root = Documents();
    return [path isEqualToString:root] || [path hasPrefix:[root stringByAppendingString:@"/"]];
}
static NSDictionary *Grant(NSURL *url, NSString *bookmark) {
    BOOL acquired = [url startAccessingSecurityScopedResource];
    NSString *path = url.path.stringByResolvingSymlinksInPath;
    BOOL internal = Internal(path);
    if (!acquired && !internal) return Failure(@"「ファイル」でアクセスを許可し直す");
    NSError *error = nil;
    __block NSURL *checked;
    NSFileCoordinator *coordinator = [[NSFileCoordinator alloc] initWithFilePresenter:nil];
    [coordinator coordinateReadingItemAtURL:url options:NSFileCoordinatorReadingImmediatelyAvailableMetadataOnly error:&error byAccessor:^(NSURL *item) {
        if ([item.path.stringByResolvingSymlinksInPath isEqualToString:path]) checked = item;
    }];
    if (!checked || error) {
        if (acquired) [url stopAccessingSecurityScopedResource];
        return Failure(error.localizedDescription ?: @"選択した項目が移動した");
    }
    if (internal) {
        if (acquired) [url stopAccessingSecurityScopedResource];
        return @{@"path":path};
    }
    if (!bookmark) {
        NSData *data = [url bookmarkDataWithOptions:NSURLBookmarkCreationMinimalBookmark
                     includingResourceValuesForKeys:nil relativeToURL:nil error:&error];
        bookmark = [data base64EncodedStringWithOptions:0];
    }
    if (!bookmark.length) {
        [url stopAccessingSecurityScopedResource];
        return Failure(error.localizedDescription);
    }
    @synchronized (grants) {
        if (grants[bookmark]) [url stopAccessingSecurityScopedResource];
        else grants[bookmark] = url;
    }
    return @{@"path":path, @"bookmark":bookmark};
}
static NSDictionary *Access(NSDictionary *r) {
    NSString *bookmark = r[@"bookmark"], *path = r[@"path"];
    NSData *data = [[NSData alloc] initWithBase64EncodedString:bookmark options:0];
    BOOL stale = NO;
    NSURL *url = data ? [NSURL URLByResolvingBookmarkData:data options:0 relativeToURL:nil bookmarkDataIsStale:&stale error:nil] : nil;
    if (!url || stale || ![url.path.stringByResolvingSymlinksInPath isEqualToString:path])
        return Failure(@"保存場所の許可が切れた。「ファイル」で選択し直す");
    // Check the bookmark even if its scope is already open. A moved file
    // must not confer permission on the replacement at its former path.
    @synchronized (grants) {
        NSURL *held = grants[bookmark];
        if (held && [held.path.stringByResolvingSymlinksInPath isEqualToString:path]) return @{};
    }
    return Grant(url, bookmark);
}

@interface N2KCoordinator : NSObject <UIDocumentPickerDelegate, UNUserNotificationCenterDelegate>
@end
static N2KCoordinator *coordinator;
@implementation N2KCoordinator
- (void)documentPickerWasCancelled:(UIDocumentPickerViewController *)controller {
    Event(@{@"op":@"picked"});
}
- (void)documentPicker:(UIDocumentPickerViewController *)controller didPickDocumentsAtURLs:(NSArray<NSURL *> *)urls {
    NSURL *item = urls.firstObject;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED,0), ^{
        NSDictionary *entry = item ? Grant(item,nil) : Failure(@"保存先を指定する");
        Event(entry[@"error"] ? @{@"op":@"picked",@"error":entry[@"error"]} : @{@"op":@"picked",@"selection":entry});
    });
}
- (void)userNotificationCenter:(UNUserNotificationCenter *)center willPresentNotification:(UNNotification *)notification withCompletionHandler:(void (^)(UNNotificationPresentationOptions))completion {
    completion(UNNotificationPresentationOptionBanner);
}
- (void)power {
    UIDeviceBatteryState state = UIDevice.currentDevice.batteryState;
    atomic_store(&charging, state == UIDeviceBatteryStateCharging || state == UIDeviceBatteryStateFull);
}
- (void)launched:(NSNotification *)notification {
    UIDevice.currentDevice.batteryMonitoringEnabled = YES;
    [self power];
    UNUserNotificationCenter.currentNotificationCenter.delegate = self;
}
- (void)activated:(NSNotification *)notification {
    EndGrace();
    if (seen == -1) seen = UIPasteboard.generalPasteboard.changeCount;
    Event(@{@"op":@"active",@"value":@YES});
}
- (void)inactive:(NSNotification *)notification { Event(@{@"op":@"active",@"value":@NO}); }
- (void)background:(NSNotification *)notification {
    Schedule();
    if (backgroundTask || grace != UIBackgroundTaskInvalid) return;
    grace = [UIApplication.sharedApplication beginBackgroundTaskWithName:@"N2K transfer" expirationHandler:^{
        if (!backgroundTask) Event(@{@"op":@"expired"});
        EndGrace();
    }];
    if (grace == UIBackgroundTaskInvalid) Event(@{@"op":@"expired"});
}
- (void)battery:(NSNotification *)notification { [self power]; }
@end

static void Install(void) {
    // Duplicate BGTask registration terminates the process. Read the final
    // identifier from the installed bundle in case a signer rebased it.
    if (coordinator) return;
    grace = UIBackgroundTaskInvalid;
    grants = [NSMutableDictionary new];
    coordinator = [N2KCoordinator new];
    NSNotificationCenter *nc = NSNotificationCenter.defaultCenter;
    [nc addObserver:coordinator selector:@selector(launched:) name:UIApplicationDidFinishLaunchingNotification object:nil];
    [nc addObserver:coordinator selector:@selector(activated:) name:UIApplicationDidBecomeActiveNotification object:nil];
    [nc addObserver:coordinator selector:@selector(inactive:) name:UIApplicationWillResignActiveNotification object:nil];
    [nc addObserver:coordinator selector:@selector(background:) name:UIApplicationDidEnterBackgroundNotification object:nil];
    [nc addObserver:coordinator selector:@selector(battery:) name:UIDeviceBatteryStateDidChangeNotification object:nil];
    NSArray *identifiers = [NSBundle.mainBundle objectForInfoDictionaryKey:@"BGTaskSchedulerPermittedIdentifiers"];
    if (![identifiers isKindOfClass:NSArray.class] || identifiers.count != 1 ||
        ![identifiers.firstObject isKindOfClass:NSString.class] || ![identifiers.firstObject length]) return;
    TaskID = [identifiers.firstObject copy];
    BOOL registered = [BGTaskScheduler.sharedScheduler registerForTaskWithIdentifier:TaskID usingQueue:dispatch_get_main_queue()
        launchHandler:^(__kindof BGTask *job) {
            EndGrace();
            backgroundTask = job;
            taskToken = NSUUID.UUID.UUIDString;
            Schedule();
            NSString *token = taskToken;
            job.expirationHandler = ^{
                dispatch_async(dispatch_get_main_queue(), ^{
                    if (![taskToken isEqualToString:token]) return;
                    Event(@{@"op":@"expired"});
                    [backgroundTask setTaskCompletedWithSuccess:NO];
                    backgroundTask = nil;
                    taskToken = nil;
                });
            };
            Event(@{@"op":@"background",@"task":token});
        }];
    if (!registered) TaskID = nil;
}

static NSDictionary *Clipboard(NSDictionary *r) {
    UIApplication *app = UIApplication.sharedApplication;
    if (app.applicationState != UIApplicationStateActive) return @{};
    UIPasteboard *paste = UIPasteboard.generalPasteboard;
    NSString *op = r[@"op"];
    if ([op isEqualToString:@"change"]) {
        NSInteger current = paste.changeCount;
        BOOL changed = seen != current || [r[@"manual"] boolValue];
        seen = current;
        return @{@"changed":@(changed), @"sequence":@(current)};
    }
    if ([op isEqualToString:@"read"]) {
        if (paste.changeCount != [r[@"sequence"] integerValue]) return @{};
        NSUInteger mask = [r[@"mask"] unsignedIntegerValue];
        NSString *dir = r[@"path"];
        if ([paste containsPasteboardTypes:@[@"org.nspasteboard.ConcealedType", @"org.nspasteboard.TransientType"]])
            return @{@"sensitive":@YES};
        if (mask & 14) {
            // Only copy representations supplied by the OS. Never dereference
            // a file URL placed in the clipboard by another application.
            NSUInteger count = 0;
            for (NSDictionary *item in paste.items) {
                for (NSString *key in item) {
                    UTType *type = [UTType typeWithIdentifier:key];
                    if (!type || [type conformsToType:UTTypeURL] || [type conformsToType:UTTypeText] ||
                        ![type conformsToType:UTTypeData]) continue;
                    BOOL media = [type conformsToType:UTTypeImage] || [type conformsToType:UTTypeMovie] || [type conformsToType:UTTypeAudio];
                    if (!(mask & (media ? 2 : 4))) continue;
                    id value = item[key];
                    NSData *data = [value isKindOfClass:NSData.class] ? value : nil;
                    NSString *ext = type.preferredFilenameExtension;
                    if ([value isKindOfClass:UIImage.class]) { data = UIImagePNGRepresentation(value); ext = @"png"; }
                    if (!data.length || !ext.length || [ext containsString:@"/"]) continue;
                    NSString *name = [NSString stringWithFormat:@"clipboard-%lu.%@",(unsigned long)++count,ext];
                    if (count > 128 || ![data writeToFile:[dir stringByAppendingPathComponent:name] options:NSDataWritingWithoutOverwriting error:nil])
                        return Failure(@"クリップボードのデータを一時保存できない");
                    break;
                }
            }
            if (count) return @{@"files":@YES};
        }
        if ((mask & 1) && paste.hasStrings) {
            NSString *text = paste.string;
            if (text.length) return @{@"text":text};
        }
        return @{};
    }
    if ([r[@"auto"] boolValue] && (paste.changeCount != seen || !n2k_ios_can_copy([r[@"serial"] unsignedLongLongValue]))) return @{};
    if (r[@"text"]) {
        // An authenticated peer's text must not be forwarded to other
        // devices through Universal Clipboard.
        [paste setItems:@[@{UTTypeUTF8PlainText.identifier:r[@"text"]}]
                options:@{UIPasteboardOptionLocalOnly:@YES}];
    }
    else {
        NSMutableArray *urls = [NSMutableArray new];
        for (NSString *path in r[@"paths"]) [urls addObject:[NSURL fileURLWithPath:path]];
        if (!urls.count) return @{};
        if ([r[@"share"] boolValue]) {
            UIViewController *root = Presenter();
            if (!root) return @{};
            UIActivityViewController *sheet = [[UIActivityViewController alloc] initWithActivityItems:urls applicationActivities:nil];
            sheet.popoverPresentationController.sourceView = root.view;
            sheet.popoverPresentationController.sourceRect = CGRectMake(CGRectGetMidX(root.view.bounds), CGRectGetMidY(root.view.bounds),1,1);
            [root presentViewController:sheet animated:YES completion:nil];
        } else {
            NSMutableArray *providers = [NSMutableArray new];
            for (NSURL *url in urls) {
                NSItemProvider *item = [[NSItemProvider alloc] initWithContentsOfURL:url];
                if (!item) return @{};
                item.suggestedName = url.lastPathComponent;
                [providers addObject:item];
            }
            [paste setItemProviders:providers localOnly:YES expirationDate:[NSDate dateWithTimeIntervalSinceNow:86400]];
        }
    }
    seen = paste.changeCount;
    return @{@"ok":@YES};
}

static NSDictionary *MainCommand(NSDictionary *r) {
    NSString *op = r[@"op"];
    if ([op isEqualToString:@"notifications"]) {
        [UNUserNotificationCenter.currentNotificationCenter requestAuthorizationWithOptions:UNAuthorizationOptionAlert | UNAuthorizationOptionSound
          completionHandler:^(BOOL ok, NSError *error) {
            if (!ok) dispatch_async(dispatch_get_main_queue(), ^{
                [UIApplication.sharedApplication openURL:[NSURL URLWithString:UIApplicationOpenSettingsURLString] options:@{} completionHandler:nil];
            });
        }];
    } else if ([op isEqualToString:@"pick"]) {
        if ([r[@"photos"] boolValue]) {
            [PHPhotoLibrary requestAuthorizationForAccessLevel:PHAccessLevelReadWrite handler:^(PHAuthorizationStatus state) {
                BOOL ok = state == PHAuthorizationStatusAuthorized || state == PHAuthorizationStatusLimited;
                Event(ok ? @{@"op":@"picked",@"selection":@{@"path":@"写真とビデオ"}} :
                           @{@"op":@"picked",@"error":@"「設定」で写真へのアクセスを許可する"});
            }];
        } else {
            UIViewController *root = Presenter();
            if (!root) return Failure(@"「ファイル」を開けない");
            UTType *type = [r[@"file"] boolValue] ? UTTypeData : UTTypeFolder;
            UIDocumentPickerViewController *picker = [[UIDocumentPickerViewController alloc] initForOpeningContentTypes:@[type] asCopy:NO];
            picker.delegate = coordinator;
            picker.allowsMultipleSelection = NO;
            [root presentViewController:picker animated:YES completion:nil];
        }
    } else if ([op isEqualToString:@"open"]) {
        UIViewController *root = Presenter();
        if (!root) return Failure(@"前面で開く");
        if ([r[@"photos"] boolValue]) {
            [UIApplication.sharedApplication openURL:[NSURL URLWithString:@"photos-redirect://"] options:@{}
                completionHandler:^(BOOL opened) {
                    if (opened) return;
                    UIAlertController *info = [UIAlertController alertControllerWithTitle:@"写真とビデオ"
                        message:@"「写真」アプリを開いて原本を確認する。" preferredStyle:UIAlertControllerStyleAlert];
                    [info addAction:[UIAlertAction actionWithTitle:@"OK" style:UIAlertActionStyleDefault handler:nil]];
                    [root presentViewController:info animated:YES completion:nil];
                }];
        } else {
            // Never include the user's private file-provider path in a
            // custom URL scheme that another application could register.
            UIDocumentPickerViewController *browser = [[UIDocumentPickerViewController alloc]
                initForOpeningContentTypes:@[UTTypeData] asCopy:NO];
            browser.directoryURL = [NSURL fileURLWithPath:r[@"path"] isDirectory:YES];
            [root presentViewController:browser animated:YES completion:nil];
        }
    } else if ([op isEqualToString:@"scan"]) {
        NSInteger step = [r[@"step"] integerValue];
        if (step == 1) {
            UIViewController *root=Presenter();
            if (!root || scanner) return Failure(@"カメラを開けない");
            scanner=[N2KScanner new];
            scanner.modalPresentationStyle=UIModalPresentationFullScreen;
            [root presentViewController:scanner animated:YES completion:nil];
        } else if (step == 2) {
            scanner.step=2;
            scanner.instructions.text=@"2 / 2   そのまま確認用 QR コードを読み取る";
        } else [scanner finish];
    } else if ([op isEqualToString:@"configure"]) {
        resident = [r[@"resident"] boolValue];
        Schedule();
    } else if ([op isEqualToString:@"finished"]) {
        if ([taskToken isEqualToString:r[@"task"]]) {
            Event(@{@"op":@"expired"});
            [backgroundTask setTaskCompletedWithSuccess:[r[@"success"] boolValue]];
            backgroundTask=nil;
            taskToken=nil;
        }
    } else return Clipboard(r);
    return @{};
}

static NSDictionary *Command(NSDictionary *r) {
    NSString *op = r[@"op"];
    if ([op isEqualToString:@"install"]) { Install(); return @{}; }
    if ([op isEqualToString:@"info"]) {
        NSFileManager *manager = NSFileManager.defaultManager;
        NSURL *support = [manager URLForDirectory:NSApplicationSupportDirectory inDomain:NSUserDomainMask appropriateForURL:nil create:YES error:nil];
        if (!support) return Failure(@"アプリの保存先が見つからない");
        NSURL *state = [support URLByAppendingPathComponent:@"N2K" isDirectory:YES];
        [manager createDirectoryAtURL:state withIntermediateDirectories:YES attributes:@{NSFilePosixPermissions:@0700} error:nil];
        [state setResourceValue:@YES forKey:NSURLIsExcludedFromBackupKey error:nil];
        NSString *docs=Documents();
        return @{@"state":state.path.stringByResolvingSymlinksInPath,@"shared":docs,@"inbox":[docs stringByAppendingPathComponent:@"Sync"],
                 @"device":@"iOS",@"all_files":@NO,@"lan":@YES,@"usb":@NO,@"resident":@YES};
    }
    if ([op isEqualToString:@"power"]) return @{@"charging":@(atomic_load(&charging))};
    if ([op isEqualToString:@"access"]) return Access(r);
    if ([op isEqualToString:@"photos"] || [op isEqualToString:@"export"] || [op isEqualToString:@"deletePhoto"])
        return N2KPhotos(r);
    if ([op isEqualToString:@"notice"]) {
        UNUserNotificationCenter *center = UNUserNotificationCenter.currentNotificationCenter;
        NSString *identifier = [@"io.n2k." stringByAppendingString:r[@"id"]];
        if (![r[@"message"] length]) {
            [center removePendingNotificationRequestsWithIdentifiers:@[identifier]];
            [center removeDeliveredNotificationsWithIdentifiers:@[identifier]];
        } else {
            UNMutableNotificationContent *content=[UNMutableNotificationContent new];
            content.title=@"N2K";
            content.body=r[@"message"];
            [center addNotificationRequest:[UNNotificationRequest requestWithIdentifier:identifier content:content trigger:nil] withCompletionHandler:nil];
        }
        return @{};
    }
    // Configuration and scanner updates can originate under an engine lock.
    // Never synchronously block a worker that the UI might be waiting for.
    if ([op isEqualToString:@"configure"] || [op isEqualToString:@"finished"] ||
        ([op isEqualToString:@"scan"] && [r[@"step"] integerValue] != 1)) {
        dispatch_async(dispatch_get_main_queue(), ^{ MainCommand(r); });
        return @{};
    }
    if (NSThread.isMainThread) return MainCommand(r);
    __block NSDictionary *reply;
    dispatch_sync(dispatch_get_main_queue(), ^{ reply=MainCommand(r); });
    return reply;
}

char *n2k_ios_call(const char *request) {
    @autoreleasepool {
        NSData *data = [NSData dataWithBytes:request length:strlen(request)];
        NSDictionary *query = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
        NSDictionary *result = query ? Command(query) : Failure(@"iOS への操作が不正");
        NSData *json = [NSJSONSerialization dataWithJSONObject:result options:0 error:nil];
        NSString *reply = [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding];
        return reply ? strdup(reply.UTF8String) : NULL;
    }
}
void n2k_ios_free(char *reply) {
    if (reply) {
        volatile char *p = reply;
        while (*p) *p++ = 0;
        free(reply);
    }
}
