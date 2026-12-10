{
  linuxPackages,
  pkgsStatic,
  makeModulesClosure,
  makeInitrdNG,
  runCommand,
  writeScript,
  emptyDirectory,
}:
let
  kernel = linuxPackages.kernel;
  busybox = pkgsStatic.busybox;
  modules = makeModulesClosure {
    kernel = kernel.modules;
    firmware = emptyDirectory;
    rootModules = [
      "virtio_pci"
      "virtio_console"
      "vsock"
      "vmw_vsock_virtio_transport"
    ];
    allowMissing = true;
  };
  modulesDir = runCommand "remowt-guest-rig-modules" { } ''
    mkdir -p $out
    cp -r ${modules}/lib/modules $out/
  '';
  init = writeScript "init" ''
    #!/bin/busybox sh
    /bin/busybox --install -s /bin
    export PATH=/bin
    mkdir -p /proc /sys /dev /tmp /run
    mount -t proc proc /proc
    mount -t sysfs sys /sys
    mount -t devtmpfs dev /dev
    mount -t tmpfs tmp /tmp
    for m in virtio_pci virtio_console vsock vmw_vsock_virtio_transport; do modprobe $m; done
    agent() {
      while :; do
        /remowt-agent real-agent --local "$@"
        echo "remowt-agent $* exited with $?"
        sleep 0.2
      done
    }
    for arg in $(cat /proc/cmdline); do
      case "$arg" in
        remowt.serial=*) agent --serial "''${arg#remowt.serial=}" & ;;
        remowt.vsock=*) agent --vsock "''${arg#remowt.vsock=}" & ;;
      esac
    done
    echo remowt-guest-rig ready
    while :; do sleep 3600; done
  '';
  initrd = makeInitrdNG {
    name = "remowt-guest-rig-initrd";
    compressor = "gzip";
    contents = [
      {
        source = init;
        target = "/init";
      }
      {
        source = "${busybox}/bin/busybox";
        target = "/bin/busybox";
      }
      {
        source = modulesDir;
        target = "/lib";
      }
    ];
  };
in
runCommand "remowt-guest-rig" { } ''
  mkdir -p $out
  ln -s ${kernel}/bzImage $out/bzImage
  ln -s ${initrd}/initrd $out/initrd
''
