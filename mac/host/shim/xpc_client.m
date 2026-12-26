/* SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1 */
#import <Foundation/Foundation.h>
#import <Security/Security.h>
#include <stdatomic.h>

typedef void (*gh_host_xpc_line_cb)(void *ctx, const char *line);
typedef void (*gh_host_xpc_close_cb)(void *ctx);

static NSString *const kAgentMachService = @"com.ruxn.guesthouse.agent";

/* Selector names match AgentService / AgentListener in mac/Shared/AgentXPC.swift. */
@protocol GHHostXpcListener
- (void)event:(NSString *)line;
@end

@protocol GHHostXpcService
- (void)request:(NSString *)line reply:(void (^)(NSString *))reply;
- (void)subscribe:(id<GHHostXpcListener>)listener;
@end

@interface GHHostXpcClient : NSObject <GHHostXpcListener> {
@public
    atomic_bool closed;
}
@property (nonatomic, strong) NSXPCConnection *connection;
@property (nonatomic, assign) gh_host_xpc_line_cb onLine;
@property (nonatomic, assign) gh_host_xpc_close_cb onClose;
@property (nonatomic, assign) void *ctx;
@end

@implementation GHHostXpcClient
- (void)event:(NSString *)line {
    if (!atomic_load(&self->closed) && self.onLine && line) {
        self.onLine(self.ctx, line.UTF8String);
    }
}

- (void)notifyClosed {
    if (!atomic_exchange(&self->closed, true)) {
        gh_host_xpc_close_cb cb = self.onClose;
        void *ctx = self.ctx;
        if (cb) {
            cb(ctx);
        }
    }
}
@end

static NSString *host_xpc_peer_requirement(void) {
    SecCodeRef code = NULL;
    NSString *team = nil;
    if (SecCodeCopySelf(kSecCSDefaultFlags, &code) == errSecSuccess && code) {
        SecStaticCodeRef sc = NULL;
        if (SecCodeCopyStaticCode(code, kSecCSDefaultFlags, &sc) == errSecSuccess && sc) {
            CFDictionaryRef info = NULL;
            if (SecCodeCopySigningInformation(sc, kSecCSSigningInformation, &info) == errSecSuccess && info) {
                NSDictionary *dict = (__bridge NSDictionary *)info;
                NSString *t = dict[(__bridge NSString *)kSecCodeInfoTeamIdentifier];
                if ([t isKindOfClass:[NSString class]] && t.length > 0) {
                    team = [t copy];
                }
                CFRelease(info);
            }
            CFRelease(sc);
        }
        CFRelease(code);
    }
    NSString *base = @"identifier \"com.ruxn.guesthouse.agent\"";
    if (!team) {
        return base;
    }
    return [NSString stringWithFormat:@"%@ and anchor apple generic and certificate leaf[subject.OU] = \"%@\"",
            base, team];
}

void *gh_host_xpc_open(gh_host_xpc_line_cb on_line, gh_host_xpc_close_cb on_close, void *ctx) {
    @autoreleasepool {
        GHHostXpcClient *client = [[GHHostXpcClient alloc] init];
        atomic_init(&client->closed, false);
        client.onLine = on_line;
        client.onClose = on_close;
        client.ctx = ctx;

        NSXPCConnection *conn =
            [[NSXPCConnection alloc] initWithMachServiceName:kAgentMachService options:0];
        NSXPCInterface *remote = [NSXPCInterface interfaceWithProtocol:@protocol(GHHostXpcService)];
        [remote setInterface:[NSXPCInterface interfaceWithProtocol:@protocol(GHHostXpcListener)]
                 forSelector:@selector(subscribe:)
               argumentIndex:0
                     ofReply:NO];

        conn.remoteObjectInterface = remote;
        conn.exportedInterface = [NSXPCInterface interfaceWithProtocol:@protocol(GHHostXpcListener)];
        conn.exportedObject = client;
        [conn setCodeSigningRequirement:host_xpc_peer_requirement()];

        __weak GHHostXpcClient *weakClient = client;
        void (^onClosed)(void) = ^{
            GHHostXpcClient *strong = weakClient;
            if (strong) {
                [strong notifyClosed];
            }
        };
        conn.invalidationHandler = onClosed;
        conn.interruptionHandler = onClosed;
        client.connection = conn;
        [conn resume];

        id<GHHostXpcService> svc = [conn remoteObjectProxyWithErrorHandler:^(NSError * _Nonnull err) {
            (void)err;
            GHHostXpcClient *strong = weakClient;
            if (strong) {
                [strong notifyClosed];
            }
        }];
        [svc subscribe:client];
        return (__bridge_retained void *)client;
    }
}

void gh_host_xpc_send(void *raw, const char *line) {
    if (!raw || !line) {
        return;
    }
    @autoreleasepool {
        GHHostXpcClient *client = (__bridge GHHostXpcClient *)raw;
        if (atomic_load(&client->closed)) {
            return;
        }
        NSString *payload = [NSString stringWithUTF8String:line];
        if (!payload) {
            return;
        }
        __weak GHHostXpcClient *weakClient = client;
        id<GHHostXpcService> svc = [client.connection remoteObjectProxyWithErrorHandler:^(NSError * _Nonnull err) {
            (void)err;
            GHHostXpcClient *strong = weakClient;
            if (strong) {
                [strong notifyClosed];
            }
        }];
        [svc request:payload reply:^(NSString *reply) {
            GHHostXpcClient *strong = weakClient;
            if (strong && !atomic_load(&strong->closed) && strong.onLine && reply) {
                strong.onLine(strong.ctx, reply.UTF8String);
            }
        }];
    }
}

void gh_host_xpc_close(void *raw) {
    if (!raw) {
        return;
    }
    @autoreleasepool {
        GHHostXpcClient *client = (__bridge_transfer GHHostXpcClient *)raw;
        atomic_store(&client->closed, true);
        client.onLine = NULL;
        client.onClose = NULL;
        client.connection.invalidationHandler = nil;
        client.connection.interruptionHandler = nil;
        [client.connection invalidate];
    }
}
