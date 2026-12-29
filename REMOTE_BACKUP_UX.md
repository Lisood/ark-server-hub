# Remote copies

Remote copies are optional. Set up one destination in the local Windows Hub under **Backups → Remote copies** or **App settings → Tools → Earlier settings → Remote copies**. The second route works without a server profile. Connected clients, including the service-backed Linux desktop, cannot configure uploads or browse storage. Keep local backups and a separate record of your recovery password.

## Connect and check

1. Choose **Amazon S3**, **S3 compatible** or **Network folder**. Use an existing private bucket or mounted directory. The optional folder prefix defaults to `ark`.
2. For S3, enter the bucket, signing region and a dedicated access key pair. For compatible storage, also enter an HTTPS origin such as `https://storage.example.com:9000`. The service must support path-style addressing, Signature Version 4, multipart uploads, ETags and conditional writes. Redirects and insecure certificates are rejected. Session tokens and role assumption are outside this version.
3. For NAS, select a trusted, existing absolute folder using the desktop account's permissions. Check that the intended share is mounted before saving. For a destination set up before Beta 4, save its settings again while the share is online to record its folder identity. The Hub checks that identity when browsing or transferring. If another folder appears at the same path, reconnect the original share. Some storage systems change file IDs on remount. If that happens, verify the destination independently, resolve queued jobs and disconnect before setting it up again. Keep other writers out and require [SMB encryption](https://learn.microsoft.com/en-us/windows-server/storage/file-server/smb-security) or equivalent transport protection. The Hub cannot enforce NAS encryption or verify physical storage location.
4. Leave **Encrypt before upload** on and choose a unique, strong recovery passphrase. Save it outside this machine. With encryption off, explicitly accept that destination administrators and other readers may see player data, settings and credentials. Configure access restrictions and storage encryption separately.
5. **Save destination** validates and protects settings locally. **Test destination** requires confirmation and writes a small synthetic file under `checks/`. Hub reads it back on a share or compares the S3 HEAD size and ETag with the PUT response. It leaves the file in place. A successful test does not exercise multipart uploads or prove a restore will work.
6. Upload a test world, download the result with the browser or provider and [practice recovery](DISASTER_RECOVERY.md). Check **Transfers** for confirmation or a failure reason.

### S3 permissions

Block public access. Give the upload identity only the [multipart permissions](https://docs.aws.amazon.com/AmazonS3/latest/userguide/mpuoverview.html#mpuAndPermissions) it needs under the chosen prefix. Limit [HEAD verification](https://docs.aws.amazon.com/AmazonS3/latest/API/API_HeadObject.html) to `checks/`. For SSE-KMS multipart uploads, restrict `kms:GenerateDataKey` and `kms:Decrypt` to the appropriate key and S3 service context. Keep versioning or immutability and retention rules under separate administrative control. Configure [lifecycle expiry for abandoned multipart uploads](https://docs.aws.amazon.com/AmazonS3/latest/userguide/mpu-abort-incomplete-mpu-lifecycle-config.html). Uploads need no list permission. The Hub never needs permission to delete completed objects.

This example AWS identity policy assumes the default `ark` prefix. Substitute your bucket and prefix in both resources. Check for broader grants on the identity and bucket. Granting PutObject can permit overwrites by other software using the same credentials. For stronger protection enforce conditional writes in the bucket policy and test multipart initiation and completion under that policy.

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": ["s3:PutObject", "s3:AbortMultipartUpload"],
      "Resource": "arn:aws:s3:::example-backup-bucket/ark/*",
      "Condition": {"Bool": {"aws:SecureTransport": "true"}}
    },
    {
      "Effect": "Allow",
      "Action": "s3:GetObject",
      "Resource": "arn:aws:s3:::example-backup-bucket/ark/checks/*",
      "Condition": {"Bool": {"aws:SecureTransport": "true"}}
    }
  ]
}
```

Each new object uses a time stamp, a random 128-bit identifier and the original filename under `worlds/`, `settings/`, `disaster/` or `checks/`. The Hub requests [create-only writes](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html), signs SHA-256 payload hashes and checks the [multipart completion body](https://docs.aws.amazon.com/AmazonS3/latest/API/API_CompleteMultipartUpload.html) for errors even on HTTP 200. The S3 limit here is 625 GiB including encryption overhead. A dropped acknowledgement can leave a successful upload with an uncertain local result. Check the destination before resubmitting.

### Optional remote browsing

Open **Browse remote backups → List backups** to request filenames and sizes. The browser uses the saved connection, including on a replacement installation. It recognises the Hub's folder and filename conventions under the chosen prefix. Other installations sharing the prefix can be visible. Use a dedicated prefix and separate permissions per trust boundary.

The Hub reads the listing in the background, sorts all recognised copies by queue time (newest first), then displays 50 per page. Filter by world, settings or full Hub recovery without another storage request. Refresh to pick up changes. A scan stops at 50,000 entries or 500 S3 list requests and reports an error if more remain. For larger collections use the provider's browser. Listing may incur provider charges.

For upload-only credentials, download separately with a recovery identity. To enable the in-app browser, grant [ListObjectsV2](https://docs.aws.amazon.com/AmazonS3/latest/API/API_ListObjectsV2.html) on the bucket and [GetObject](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html) on the backup objects. These optional AWS statements assume the default prefix. Compatible providers must also support byte ranges and ETags for large objects. NAS accounts need directory listing and file read access.

```json
[
  {
    "Effect": "Allow",
    "Action": "s3:ListBucket",
    "Resource": "arn:aws:s3:::example-backup-bucket",
    "Condition": {"StringEquals": {"s3:prefix": "ark/"}, "Bool": {"aws:SecureTransport": "true"}}
  },
  {
    "Effect": "Allow",
    "Action": "s3:GetObject",
    "Resource": [
      "arn:aws:s3:::example-backup-bucket/ark/worlds/*",
      "arn:aws:s3:::example-backup-bucket/ark/settings/*",
      "arn:aws:s3:::example-backup-bucket/ark/disaster/*"
    ],
    "Condition": {"Bool": {"aws:SecureTransport": "true"}}
  }
]
```

Downloads use the transfer cap. Quiet hours stop a download unless you explicitly allow that download during quiet hours. This exception applies once. Uploads stay paused during quiet hours and the speed limit stays in effect. Restart an interrupted download manually. Stay on the browser while it verifies the file. The in-app verifier accepts downloads up to 256 GiB with up to 256 GiB expanded and 64 GiB per ZIP member. Leave space for a private temporary download, the decrypted data and the final copy. Use a separate client and offline recovery for larger objects. A successful integrity check cannot establish who created a destination-protected copy. See the [restore steps](DISASTER_RECOVERY.md).

### Protection and recovery

An encrypted `.ashb` copy uses a per-file random salt, [Argon2id with the second RFC 9106 profile](https://www.rfc-editor.org/rfc/rfc9106.html#section-4) (64 MiB, three passes, four lanes) and [AES-256-GCM](https://csrc.nist.gov/pubs/sp/800/38/d/final). The Hub authenticates the header, sequence, length and final marker for each 64 KiB chunk. Filenames, object sizes and timing remain visible. The file format is specific to Hub. Keep a compatible Hub installer with your recovery materials.

The protected local queue contains the credentials needed to run unattended. Protect the logged-in account. On Windows the Hub uses DPAPI. On Linux protect the local sealing key. Changing the destination or protection requires an empty queue and fresh credentials. Changing a password does not re-encrypt older copies. Disconnecting leaves remote files in place.

## Choose what to send

| Source | Manual action | Automatic option |
| --- | --- | --- |
| World | Choose a completed Hub ZIP for the current server or use **Upload copy** on its row. | Queue newly completed world backups for all local profiles. |
| Hub settings | Choose a dated copy containing Hub preferences and server profiles. | Queue new ordinary history copies. |
| Full Hub | Confirm the upload of private state, including local credentials and database copies. | Enable one encrypted snapshot per local date in the allowed window. |

Automatic options start off. Enabling one does not scan old backups. Full snapshots always require local encryption and exclude worlds, installed software and the upload configuration. Windows-protected secrets may require the original machine and account. See [recovery scope and limits](DISASTER_RECOVERY.md#scope-and-limits).

## Keep transfers away from play time

The Hub must be running. By default, one upload runs at a time at 1,024 KiB/s (about 8.39 Mbps of payload), with a 60-second gap. Set either value to zero to remove that limit. Leave headroom for players and protocol overhead. The limit applies to payload sent by the Hub. It cannot control other applications, network filesystem caching or local backup reads.

Under **Schedule & bandwidth**, automatic copies start in the 01:00–06:00 local window by default. Windows can cross midnight. Equal start and end hours allow automatic copies all day. Use the quiet hours switch to block transfers during play. Manual work has priority over waiting automatic work and can run outside the upload window. Quiet hours stop both, including destination tests.

The queue holds up to 256 jobs. For each map only the newest automatic world backup waits: a newer one takes the place of the one before it. Manual copies, the active copy and the last copy from before a world shrank are not replaced. **Pause uploads** preserves pending jobs. **Clear queue** cancels waiting work. **Stop all** also requests interruption of the active copy. Network calls already in progress may finish. Transient S3 part failures get two retries. Automatic jobs retry after 1, 5, 15 and 60 minutes when allowed. If the last retry fails too, the Hub tells you at most once a day until a copy arrives. Check the destination after an uncertain final response. Existing local retention still applies, so keep the source available until confirmation.

When the queue fills, the Hub first removes waiting automatic jobs whose local backup no longer exists and reports the count in recent activity. An automatic job that finds its source removed is also dropped without retries. Manual requests, the active copy and jobs whose folder is unreachable stay queued. This cleanup leaves local and remote files untouched.

Open **Confirmed copies by server** to see the last upload the destination accepted for each map and server. A manual upload of an old ZIP can be the most recent confirmation. Check the filename as well as the upload time. The skipped count covers automatic copies missed while the queue was full or destination settings were changing. Queue missing backups manually while their local files still exist. A successful automatic upload queued after the last skip clears the warning. That means automatic copying has resumed. Earlier gaps may still need attention. Changing destinations clears these records.

During a pause or closed window, the open Hub can retain the network-folder write position or completed S3 parts. It resends an interrupted S3 part, so provide enough time to finish at least one part (8–64 MiB). A manual upload outside the automatic window can displace a suspended automatic copy. Closing Hub, editing or recovering while paused, or losing the remote session can also require a fresh upload from the beginning. Pending jobs and the paused setting survive a normal restart. The Hub never saves unfinished plaintext disaster snapshots for reuse.

## Design and release checks

The panel follows [Microsoft's progress guidance](https://learn.microsoft.com/en-us/windows/apps/design/controls/progress-controls) for indeterminate preparation, measured transfer progress and a separate confirmation state. Text conveys errors and queue outcomes, following [WCAG error identification](https://www.w3.org/WAI/WCAG22/Understanding/error-identification.html) and [status messages](https://www.w3.org/WAI/WCAG22/Understanding/status-messages.html). Sensitive actions have explicit confirm and cancel controls without a deadline.

- Verify keyboard and screen reader operation, high scaling, long paths and narrow panes. Confirm that secrets stay masked and leave the form when navigating away.
- Exercise a real bucket, a compatible service and an encrypted NAS share with narrowly scoped permissions. Test expired keys, clock skew, wrong region, blocked HEAD, certificate failures, lost mounts, quota exhaustion and dropped connections. Check for abandoned multipart uploads or partial files after forced termination.
- Measure throughput, frame responsiveness, CPU, memory and player latency during a large transfer. Test midnight, quiet hours, pause, cancellation, application restart and a backup removed by local retention.
- Restore all three kinds on an isolated machine. Verify wrong-password and tamper rejection, recovered database consistency, permission boundaries and preservation of existing files. Include a new Windows account and a Linux desktop.
