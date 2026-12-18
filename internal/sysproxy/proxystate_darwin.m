//go:build darwin && cgo

#import <Foundation/Foundation.h>
#import <SystemConfiguration/SystemConfiguration.h>

const char *singctlProxyError(int code) {
    return SCErrorString(code);
}

// Keep the active and persistent dictionaries separate: either can contain
// fields supplied by another application. Only merge the five proxy fields.
static NSDictionary *mergeFields(NSDictionary *base, NSDictionary *fields) {
    NSMutableDictionary *result = [NSMutableDictionary dictionary];
    if (base) [result addEntriesFromDictionary:base];
    for (NSString *key in fields) {
        id value = fields[key];
        if (value == [NSNull null]) [result removeObjectForKey:key];
        else result[key] = value;
    }
    return result;
}

static int updateService(SCPreferencesRef prefs, SCNetworkServiceRef service, NSDictionary *fields) {
    SCNetworkProtocolRef proto = SCNetworkServiceCopyProtocol(service, kSCEntNetProxies);
    if (!proto) return kSCStatusNoKey;
    CFStringRef key = SCDynamicStoreKeyCreateNetworkServiceEntity(NULL, kSCDynamicStoreDomainSetup,
        SCNetworkServiceGetServiceID(service), kSCEntNetProxies);
    CFPropertyListRef live = SCDynamicStoreCopyValue(NULL, key);
    int status = kSCStatusOK;
    if (!live && SCError() != kSCStatusNoKey) {
        status = SCError();
    } else if (live && CFGetTypeID(live) != CFDictionaryGetTypeID()) {
        status = kSCStatusInvalidArgument;
    } else {
        NSDictionary *old = (NSDictionary *)SCNetworkProtocolGetConfiguration(proto);
        NSDictionary *saved = mergeFields(old, fields);
        NSDictionary *active = live ? mergeFields((NSDictionary *)live, fields) : saved;
        // Never call SCPreferencesApplyChanges here. It replays every service,
        // discarding temporary Setup:/Network/Service/.../DNS entries.
        if (![saved isEqual:old] &&
            (!SCNetworkProtocolSetConfiguration(proto, (CFDictionaryRef)saved) ||
             !SCPreferencesCommitChanges(prefs))) {
            status = SCError();
        } else if (!SCDynamicStoreSetValue(NULL, key, (CFDictionaryRef)active)) {
            status = SCError();
        }
    }
    if (live) CFRelease(live);
    CFRelease(key);
    CFRelease(proto);
    return status;
}

int singctlWriteProxies(const char *service, const char *json) {
    @autoreleasepool {
        NSString *name = [NSString stringWithUTF8String:service];
        NSData *bytes = [NSData dataWithBytes:json length:strlen(json)];
        NSDictionary *fields = [NSJSONSerialization JSONObjectWithData:bytes options:0 error:NULL];
        if (!name || !fields) return kSCStatusInvalidArgument;
        SCPreferencesRef prefs = SCPreferencesCreate(NULL, CFSTR("singctl"), NULL);
        if (!prefs) return SCError();
        if (!SCPreferencesLock(prefs, false)) {
            int status = SCError();
            CFRelease(prefs);
            return status;
        }
        int status = kSCStatusNoKey;
        SCNetworkSetRef set = SCNetworkSetCopyCurrent(prefs);
        CFArrayRef services = set ? SCNetworkSetCopyServices(set) : NULL;
        for (id item in (NSArray *)services) {
            SCNetworkServiceRef candidate = (SCNetworkServiceRef)item;
            if ([name isEqualToString:(NSString *)SCNetworkServiceGetName(candidate)]) {
                status = updateService(prefs, candidate, fields);
                break;
            }
        }
        if (services) CFRelease(services);
        if (set) CFRelease(set);
        SCPreferencesUnlock(prefs);
        CFRelease(prefs);
        return status;
    }
}
