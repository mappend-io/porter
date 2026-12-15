# Package downloads

A whole content package, the folder of one S2 cell's files (an L7 cell's,
for terrain packs), as a tar archive.

```
GET /download/{id}/{token}.tar
```

`id` is an [instance](/guide/layer-definitions#templates-and-instances),
whose `sourceRoot` is where its packages are: `ngc_globe_r8v3`, not one of
its layers. A layer config of its own has no packages to download. `token`
is the package's S2 token, `34694` for the L7 cell over Taichung.

```sh
# The package, as product_package_34694.tar
curl -fOJ http://localhost:3200/download/ngc_globe_r8v3/34694.tar

# A download that can carry on where it broke off: run it again to resume
curl -f -C - -o product_package_34694.tar http://localhost:3200/download/ngc_globe_r8v3/34694.tar

# Unpacked as it arrives
curl -f http://localhost:3200/download/ngc_globe_r8v3/34694.tar | tar x
```

curl can't resume with `-J` (the file name the server gives), so a
resumable download names its file with `-o`.

### In parallel

A download can be faster in several parts at once, each a range of the
archive, where one stream from S3 is slower than the link: on a link
outside AWS, four parts took a package from 19MB/s to 28MB/s (eight were no
faster). [aria2](https://aria2.github.io/) splits, resumes and joins by
itself:

```sh
aria2c -x 4 -s 4 http://localhost:3200/download/ngc_globe_r8v3/34694.tar
```

curl can fetch the parts with `--parallel`, each with its own options after
`--next`, to be joined afterwards:

```sh
url=http://localhost:3200/download/ngc_globe_r8v3/34694.tar
size=$(curl -sfI "$url" | tr -d '\r' | awk 'tolower($1) == "content-length:" { print $2 }')
part=$(( (size + 3) / 4 ))
curl --parallel \
  -f -r 0-$((part - 1)) -o part0 "$url" --next \
  -f -r $part-$((2 * part - 1)) -o part1 "$url" --next \
  -f -r $((2 * part))-$((3 * part - 1)) -o part2 "$url" --next \
  -f -r $((3 * part))- -o part3 "$url"
cat part0 part1 part2 part3 > product_package_34694.tar && rm part0 part1 part2 part3
```

The archive holds the package's folder, the instance's `sourceRoot` with
the package's token, as it is in the bucket. Its files are under the
folder's path from the part with the token on,
`product_package_34694/vricon_ste_refined/…` for a `sourceRoot` of
`s3://…/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/`, or
`S2L7_34694/…` for OWT-O's `s3://…/S2L7_{CONTENT_ROOT_TOKEN}/`. That part
names the archive. Every file is the same bytes, so the package's own
`sha256.txt` checks them:

```sh
cd product_package_34694/vricon_ste_refined && sha256sum -c sha256.txt
```

Packages and their files can't be chosen: one package, all of it.

## Response

`200 OK` · `application/x-tar`

| Request | Response |
| --- | --- |
| `GET` | `200`, the archive. `Content-Length` says how long it is before it starts, `Content-Disposition` names it `product_package_34694.tar`. |
| `GET` with a `Range` | `206`, that range of it. With an `If-Range` of another version's `ETag`, the whole of this one. |
| `GET` with an `If-None-Match` of its `ETag` | `304` |
| `HEAD` | Its headers alone: its length, without reading a file. |
| An id that isn't an instance | `404` |
| A token that isn't one of the instance's packages: not at its package level, outside its coverage | `404` |
| A package with nothing in its folder | `404` |
| A range outside the archive | `416`, with its length in `Content-Range` |

## How it's served

Nothing is built ahead of time, compressed or stored. Porter lists the
package's folder, and from the list alone knows the whole archive's layout:
each file's 512 byte header, then its bytes, padded to 512. It sends
headers as it goes and streams each file's bytes from S3 as they arrive, a
few files opened ahead so small ones don't wait on each other. The files
are compressed already (`.3tz` archives), so the archive isn't: a browser
offering gzip gets it as it is. A range is answered the same way, from the
files it falls in.

Serving a package costs Porter little CPU and no memory to speak of: 1.4s
of CPU for 2GiB of one. A download, or each part of one, goes as fast as
one stream from S3 goes: Porter added nothing measurable to a single S3
read's 18MB/s on a link outside AWS. In AWS, near the bucket, one stream
is faster.

The folder's listing is kept for a minute, so a resumed download, or one
read in several ranges at once, lists it once.

A file that changes while it's being sent ends the download with an
error, rather than sending another version's bytes: S3 objects are read
only at the ETag they were listed with. The archive's own `ETag` changes
with any of its files, so a resumed download (`If-Range`) of a package that
changed starts again from the start.

Archives are tar as POSIX.1-2001 (pax) defines it, which GNU tar, bsdtar
(Windows' and macOS' tar), 7-Zip and Python's `tarfile` read: a path longer
than 255 bytes, or a file of 8GiB or more, has an extended header.

## Behind CloudFront

Packages aren't meant to be kept by a CDN: each is gigabytes, downloaded
once or twice. Responses are sent with `Cache-Control: no-store`, but
that alone doesn't keep CloudFront from caching them: it caches for at least
a cache policy's minimum TTL, whatever the origin says, and the common
`CachingOptimized` policy's is a second. Give `/download/*` a cache behavior
of its own, with the managed `CachingDisabled` policy (every TTL 0):

| Setting | Value |
| --- | --- |
| Path pattern | `/download/*` |
| Cache policy | `CachingDisabled` |
| Origin request policy | One that forwards `Range` and `If-Range`, such as `AllViewer` |
| Allowed methods | `GET, HEAD` |

With caching off, CloudFront passes each download through as Porter sends
it:

- Any size: the 50GB limit is on what CloudFront caches.
- Its origin response timeout, 30 seconds by default, applies between
  packets as well as before the first, but not to the whole response: a
  download is a steady stream, so it's only reached if S3 stalls that long.
- Responses always have a `Content-Length`, which CloudFront needs to
  answer a range with that range rather than the whole archive.
- CloudFront doesn't compress tar archives, nor anything over 10MB.
