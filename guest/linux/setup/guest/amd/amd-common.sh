# Sourced by the AMD scripts here, after common.sh. A guest on an AMD card has a virtio GPU whose 3D
# runs on the host's card. With native context, the guest's own radeonsi and RADV drive it, which
# needs a Mesa built with amdgpu-virtio. Venus runs its Vulkan on the host's RADV instead, and needs
# nothing built. The host says which in fw_cfg.
#
# An Intel card on the xe driver goes the same way, as an experiment: the guest's iris and ANV drive
# it, with a Mesa that has the xe patch in xe/, which no distro's has. The host names that maker in
# fw_cfg too, and with nothing named the card is AMD's.
# shellcheck shell=bash disable=SC2034,SC2154  # sourced after common.sh, which sets root
amd_mode_file=$root/sys/firmware/qemu_fw_cfg/by_name/opt/guesthouse/amd-mode/raw
gpu_maker_file=$root/sys/firmware/qemu_fw_cfg/by_name/opt/guesthouse/gpu-maker/raw
amd_state=$root/var/lib/nvfwd/amd
mesa_log=$log_folder/mesa-build.log
# The package that holds RADV, by the same name in every family here. Its version says whose Mesa it is.
mesa_package=mesa-vulkan-drivers
# What the built packages' versions end in, so a Mesa from here is told from the distro's.
build_mark=guesthouse1
# A Mesa built for an Intel card has the xe patch as well, and its version says so after the mark.
xe_mark=${build_mark}xe

# native or venus, or nothing on a boot that isn't on an AMD card.
amd_mode() {
    modprobe qemu_fw_cfg 2>/dev/null
    cat "$amd_mode_file" 2>/dev/null
}

# amd, or intel for a card on the xe driver.
gpu_maker() {
    local maker
    maker=$(cat "$gpu_maker_file" 2>/dev/null)
    echo "${maker:-amd}"
}

on_intel() {
    [ "$(gpu_maker)" = intel ]
}

# What the card is called where a person reads it.
card_name() {
    if on_intel; then echo Intel; else echo AMD; fi
}

say_amd() {
    tell_host "guesthouse-amd $*"
}

# The family's own name for the distro's Mesa as it's installed now, or nothing.
mesa_version() {
    case ${own_family:-debian} in
    debian) dpkg-query -W -f '${Version}' "$mesa_package" 2>/dev/null ;;
    fedora | suse) rpm -q --qf '%{VERSION}-%{RELEASE}' "$mesa_package" 2>/dev/null ;;
    arch) pacman -Q mesa 2>/dev/null | cut -d ' ' -f 2 ;;
    esac
}

# The distro's own version of the Mesa that's installed, without the mark of a build from here.
distro_mesa_version() {
    mesa_version | sed -E "s/[+.]$build_mark(xe)?\$//"
}

# Arch's Mesa is built with amdgpu-virtio already, so it's never built here. No distro's has native
# context for xe.
mesa_has_native_context() {
    [ "${own_family:-}" = arch ] && ! on_intel
}

# A Mesa built here for an Intel card has AMD's native context too, and one built for an AMD card
# has none for Intel.
mesa_is_ours() {
    local mark=$build_mark
    ! on_intel || mark=$xe_mark
    case $(mesa_version) in
    *"$mark"*) return 0 ;;
    *) return 1 ;;
    esac
}

# The GL renderer, as a new program sees it with no display.
gl_renderer() {
    eglinfo -B -p surfaceless 2>/dev/null | sed -n 's/^OpenGL core profile renderer: //p' | head -n 1
}

# Whether this renderer is the card's own driver on native context: radeonsi, or iris on an Intel
# card, which names itself by the card alone. On virgl, the renderer names the host's too.
is_native_gl() {
    case $1 in
    virgl* | zink* | llvmpipe*) return 1 ;;
    esac
    if on_intel; then
        case $1 in
        "Mesa Intel"*) return 0 ;;
        esac
    else
        case $1 in
        *radeonsi*) return 0 ;;
        esac
    fi
    return 1
}

# The first Vulkan device's name and driver, with no display.
vulkan_device() {
    vulkaninfo --summary 2>/dev/null | awk -F '= ' '
        /deviceName/ && !name { name = $2 }
        /driverName/ && !driver { driver = $2 }
        END { if (name != "") print name " (" driver ")" }'
}

# Says on the serial port how this boot's 3D went, as the mode says it should. Fails if it didn't.
report_renderer() {
    local mode=$1 gl vulkan gl_driver=radeonsi vulkan_driver=RADV vulkan_says="(radv)"
    if on_intel; then
        gl_driver=iris
        vulkan_driver=ANV
        vulkan_says="(Intel open-source Mesa driver)"
    fi
    gl=$(gl_renderer)
    vulkan=$(vulkan_device)
    if [ "$mode" = native ]; then
        is_native_gl "$gl" || { say_amd "failed GL is on ${gl:-nothing} and not $gl_driver"; return 1; }
        case $vulkan in
        *"$vulkan_says"*) ;;
        *) say_amd "failed Vulkan is on ${vulkan:-nothing} and not $vulkan_driver"; return 1 ;;
        esac
        say_amd "native $gl, $vulkan"
    else
        case $vulkan in
        *venus*) say_amd "venus $vulkan, GL on $gl" ;;
        *) say_amd "failed Vulkan is on ${vulkan:-nothing} and not Venus"; return 1 ;;
        esac
    fi
}
