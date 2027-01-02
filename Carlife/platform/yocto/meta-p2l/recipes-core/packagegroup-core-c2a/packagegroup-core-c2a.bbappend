# Remove wpa-supplicant here because packagegroup-core-c2a expands
# C2A_SYSTEM_PACKAGES in its own recipe context (image-level :remove has no effect).
C2A_SYSTEM_PACKAGES:remove:p2l = "wpa-supplicant"
