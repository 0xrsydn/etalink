# Etalink Language

This glossary describes the proposed Etalink service. It does not
change terminology for other infrastructure services.

## Language

**Artifact**:
A named output that an owner can retain and share, such as a report, video, or
browser game. An Artifact can have several Artifact Versions.
_Avoid_: Deployment, running application

**Artifact Version**:
An immutable edition of an Artifact, including its files and presentation
information. Changing any file creates another Artifact Version.
_Avoid_: Mutable upload, replacement file

**Artifact Bundle**:
The complete set of files and presentation information supplied for one
Artifact Version.
_Avoid_: Container, executable package

**Owner**:
The person responsible for the Artifacts and their disclosure decisions.
An agent acts within the authority that the Owner grants.
_Avoid_: Agent owner, anonymous uploader

**Publisher**:
An authorized client that submits Artifact Bundles on behalf of the Owner.
Publishing does not itself grant permission to disclose an Artifact.
_Avoid_: Public uploader

**Viewer**:
A person who accesses an Artifact Version through an authorized viewing path.
_Avoid_: Publisher, administrator

**Share Grant**:
A revocable permission to view one Artifact Version. A bearer Share Grant can
be used by anyone who possesses its secret until it expires or is revoked.
_Avoid_: Public URL, identity verification

**Publication**:
An explicit decision to make one Artifact Version publicly readable without a
Share Grant. Publication does not imply inclusion in a searchable gallery.
_Avoid_: Upload, link sharing

**Presentation Profile**:
The approved browser capabilities and presentation rules for an Artifact
Version. A requested capability is not an automatic permission.
_Avoid_: Trusted artifact, unrestricted mode

**Site Origin**:
The browser origin that belongs to one Publication of a `direct-v1` Artifact
Version: a host of its own inside the site domain. It keeps the Publication's
browser storage apart from every other Publication.
_Avoid_: Custom domain, deployment URL

**Site Base**:
The domain, kept for published sites only, under which Site Origins are
created.
_Avoid_: Content domain, user content host
