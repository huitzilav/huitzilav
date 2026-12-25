// SPDX-License-Identifier: MPL-2.0
// Serves WWW with ASP.NET Core's own file answers (ranges, ETag, date) over HTTP/1.1, 2 and 3.
using System.Net;
using System.Security.Cryptography.X509Certificates;
using Microsoft.AspNetCore.Server.Kestrel.Core;
using Microsoft.Net.Http.Headers;

string Env(string name) => Environment.GetEnvironmentVariable(name) ?? throw new Exception(name);
var (www, cert) = (Env("WWW"), Env("CERT"));
if (!System.Net.Quic.QuicListener.IsSupported)
    throw new Exception("libmsquic was not found or can't be used");
var chain = new X509Certificate2Collection();
chain.ImportFromPemFile($"{cert}/chain.pem");
var leaf = X509Certificate2.CreateFromPemFile($"{cert}/chain.pem", $"{cert}/leaf.key");

var builder = WebApplication.CreateSlimBuilder();
builder.Logging.ClearProviders().AddSimpleConsole().SetMinimumLevel(LogLevel.Information)
    .AddFilter("Microsoft.AspNetCore", LogLevel.Warning);
builder.WebHost.UseKestrelHttpsConfiguration().UseQuic().ConfigureKestrel(k =>
    k.Listen(IPAddress.Loopback, int.Parse(Env("PORT")), l =>
    {
        // Adds Alt-Svc by itself.
        l.Protocols = HttpProtocols.Http1AndHttp2AndHttp3;
        l.UseHttps(h => (h.ServerCertificate, h.ServerCertificateChain) = (leaf, chain));
    }));
var app = builder.Build();
// The log that run.sh counts: client port, protocol, status, bytes, range.
var log = TextWriter.Synchronized(new StreamWriter(Env("LOG"), append: true) { AutoFlush = true });
app.Use(async (c, next) =>
{
    try { await next(c); }
    finally
    {
        log.WriteLine($"{c.Connection.RemotePort} {c.Request.Protocol} {c.Response.StatusCode} {c.Response.ContentLength} {c.Request.Headers.Range}");
    }
});
app.MapMethods("/{name}", ["GET", "HEAD"], (string name) =>
{
    var file = new FileInfo(Path.Combine(www, Path.GetFileName(name)));
    var target = file.ResolveLinkTarget(true) as FileInfo ?? file;
    if (!target.Exists) return Results.NotFound();
    var tag = new EntityTagHeaderValue($"\"{target.LastWriteTimeUtc.Ticks ^ target.Length:x}\"");
    return Results.File(target.FullName, "application/octet-stream", null, target.LastWriteTimeUtc, tag, true);
});
app.Run();
