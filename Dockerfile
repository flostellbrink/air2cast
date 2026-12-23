# The release workflow puts the static binary of each platform at
# <platform>/air2cast in the build context, for example linux/arm/v7/air2cast.
FROM scratch
ARG TARGETPLATFORM
COPY ${TARGETPLATFORM}/air2cast /air2cast
ENTRYPOINT ["/air2cast"]
