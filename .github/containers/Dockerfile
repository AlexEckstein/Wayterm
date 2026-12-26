# The images release.yml builds the Arch package and the RPM in. Nothing builds
# this file: it is here because Dependabot updates a digest in a FROM line but
# not in a workflow's `container:` key. The workflow reads each line by its
# stage name.
FROM archlinux:latest@sha256:ff915a70e9b20e35d4bd0b596df4d5955ad252c3df03b9fcc8f71890ea5ae334 AS arch
FROM fedora:latest@sha256:a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c AS rpm
