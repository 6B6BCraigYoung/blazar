#![cfg(any(target_os = "linux", target_os = "macos"))]

use blazar_transport::{AMA_SSH_PROGRAM, ama_ssh_options};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

fn expanded(home: &Path, args: &[&str]) -> String {
    // -F skips both the user's normal configuration and the system config. Our
    // fixture uses literal IPs, no Includes, no hostname canonicalization and
    // no Match exec. -G prints the effective settings without connecting.
    let output = Command::new("/usr/bin/ssh")
        .env_clear()
        .env("HOME", home)
        .env("LC_ALL", "C")
        .args(["-G", "-F"])
        .arg(home.join("config"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run the system OpenSSH config parser");
    assert!(
        output.status.success(),
        "OpenSSH rejected synthetic configuration: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn option<'a>(config: &'a str, key: &str) -> Option<&'a str> {
    config
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find_map(|(name, value)| (name == key).then_some(value))
}

fn flag(config: &str, key: &str, expected: bool) {
    let wanted = if expected {
        ["yes", "true"]
    } else {
        ["no", "false"]
    };
    assert!(
        option(config, key).is_some_and(|value| wanted.contains(&value)),
        "{key} should be {expected}, got {:?}",
        option(config, key)
    );
}

fn verify_peer(config: &str, dir: &Path, alias: &str, address: &str, port: &str) {
    assert_eq!(option(config, "hostname"), Some(address));
    assert_eq!(option(config, "port"), Some(port));
    assert_eq!(option(config, "user"), Some("fixture-user"));
    assert_eq!(
        option(config, "hostkeyalias"),
        Some(format!("key-{alias}").as_str())
    );
    assert_eq!(
        option(config, "userknownhostsfile"),
        dir.join("known").to_str()
    );
    assert_eq!(
        option(config, "globalknownhostsfile"),
        dir.join("global").to_str()
    );
    assert_eq!(
        option(config, "identityfile"),
        dir.join(format!("id-{alias}")).to_str()
    );
    for key in ["stricthostkeychecking", "batchmode", "clearallforwardings"] {
        flag(config, key, true);
    }
    for key in [
        "checkhostip",
        "forwardagent",
        "forwardx11",
        "permitlocalcommand",
        "updatehostkeys",
        "nohostauthenticationforlocalhost",
        "verifyhostkeydns",
    ] {
        flag(config, key, false);
    }
    #[cfg(target_os = "macos")]
    flag(config, "nohostauthenticationforproxycommand", false);
    assert_eq!(option(config, "localforward"), None);
    assert_eq!(option(config, "remoteforward"), None);
    assert_eq!(option(config, "proxyjump"), None);
}

#[test]
fn system_openssh_expands_pinned_ama_destination_and_ali_jump_independently() {
    assert_eq!(AMA_SSH_PROGRAM, "/usr/bin/ssh");
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let dir = temp.path();
    let files = [
        ("known", b"# synthetic user host keys\n".as_slice()),
        ("global", b"# synthetic global host keys\n".as_slice()),
    ];
    for (name, body) in files {
        fs::write(dir.join(name), body).unwrap();
    }
    let hosts = [
        ("ama-0", "192.0.2.20", "2400"),
        ("ama-1", "2001:db8::21", "2401"),
        ("ali", "192.0.2.22", "2402"),
    ];
    let mut cfg = String::new();
    for (alias, address, port) in hosts {
        cfg.push_str(&format!(
            "Host {alias}
  HostName {address}
  Port {port}
  HostKeyAlias key-{alias}
  IdentityFile {}/id-{alias}
",
            dir.display()
        ));
    }
    cfg.push_str(&format!(
        "Host *
  User fixture-user
  CanonicalizeHostname no
  CheckHostIP yes
  UserKnownHostsFile {0}/known
  GlobalKnownHostsFile {0}/global
  StrictHostKeyChecking accept-new
  BatchMode no
  UpdateHostKeys yes
  VerifyHostKeyDNS yes
  NoHostAuthenticationForLocalhost yes
  ForwardAgent yes
  ForwardX11 yes
  PermitLocalCommand yes
  ControlMaster auto
  ControlPath {0}/ambient-mux
  ControlPersist yes
  ProxyJump unwanted-hop.invalid
  LocalForward 3212 127.0.0.1:80
  RemoteForward 3213 127.0.0.1:80
",
        dir.display()
    ));
    #[cfg(target_os = "macos")]
    cfg.push_str("  NoHostAuthenticationForProxyCommand yes\n");
    fs::write(dir.join("config"), cfg).unwrap();
    let baseline = expanded(dir, &["--", "ali"]);
    assert_eq!(
        option(&baseline, "stricthostkeychecking"),
        Some("accept-new")
    );
    assert_eq!(option(&baseline, "proxyjump"), Some("unwanted-hop.invalid"));
    assert_eq!(
        option(&baseline, "controlpath"),
        dir.join("ambient-mux").to_str()
    );

    let private_socket = dir.join("session-mux");
    for (alias, address, port) in &hosts[..2] {
        let mut args = ama_ssh_options(alias).unwrap().to_vec();
        // This models the destination master. Its dedicated socket belongs to this
        // caller, while the common policy owns the complete jump command.
        args.extend([
            "-M",
            "-S",
            private_socket.to_str().unwrap(),
            "-o",
            "ControlPersist=no",
            "-o",
            "ClearAllForwardings=yes",
            "--",
            alias,
        ]);
        let destination = expanded(dir, &args);
        verify_peer(&destination, dir, alias, address, port);
        assert_eq!(option(&destination, "controlpath"), private_socket.to_str());
        flag(&destination, "controlmaster", true);
        flag(&destination, "controlpersist", false);

        let proxy = option(&destination, "proxycommand").unwrap();
        let mut argv = proxy.split_ascii_whitespace();
        assert_eq!(argv.next(), Some(AMA_SSH_PROGRAM));
        let mut jump: Vec<_> = argv.collect();
        // The real destination client expands %h/%p before it starts the jump
        // client. Reproduce only that fixed argument. Never run a shell or proxy.
        let stdio = jump.iter().position(|word| *word == "-W").unwrap();
        assert_eq!(&jump[stdio + 1..], ["'[%h]:%p'", "--", "ali"]);
        let endpoint = format!("[{address}]:{port}");
        jump[stdio + 1] = &endpoint;
        let effective_jump = expanded(dir, &jump);
        verify_peer(&effective_jump, dir, "ali", hosts[2].1, hosts[2].2);
        flag(&effective_jump, "controlmaster", false);
        flag(&effective_jump, "controlpersist", false);
        for key in ["controlpath", "proxycommand"] {
            assert!(
                matches!(option(&effective_jump, key), None | Some("none")),
                "{key}"
            );
        }
    }
    for (name, body) in files {
        assert_eq!(fs::read(dir.join(name)).unwrap(), body);
    }
}
