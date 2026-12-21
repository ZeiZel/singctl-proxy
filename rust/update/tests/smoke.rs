mod support;

use support::*;

#[test]
fn smoke_check_available_no_package_download() {
    let env = TestEnv::new();
    let bin_bytes = helper_binary(NEW_VERSION, "good");
    let published = env.server.publish_release(
        &env.key,
        NEW_VERSION,
        vec![linux_artifact("singctl-2.0.0-linux.bin", bin_bytes)],
        "Release notes for 2.0.0",
        env.clock.now(),
    );
    let (opts, _bin) = env.linux_options(OLD_VERSION);
    let reply = singctl_update::check(opts, false);
    eprintln!("reply: {:?}", reply);
    assert_eq!(reply.status, "available");
    assert_eq!(reply.version, NEW_VERSION);
    assert_eq!(reply.token, published.token);
    assert_eq!(env.server.package_requests(), 0);
    assert_eq!(env.server.manifest_requests(), 1);
}
