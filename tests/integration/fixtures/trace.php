<?php
// Trace-mode (protocol 2) fixture, served by php-fpm in trace_smoke.py.
// Declares minimal stand-ins for the observed symbols (like telemetry.php) and
// picks a scenario from ?case=…:
//   full     dumps, queries, cache/log events and a RouteMatched (named controller route)
//   closure  RouteMatched for an unnamed closure route
//   badroute a good RouteMatched, then one with an unreadable action
//   noroute  one dump, no RouteMatched
//   drop     one dump, a pause (the test sink hangs up), then more dumps
//   lifecycle Laravel lifecycle milestones (BootProviders, Route::run twice,
//            RequestHandled twice) around a RouteMatched

namespace Symfony\Component\VarDumper {
    class VarDumper
    {
        public static function dump($var) { return $var; }
    }
}

namespace Illuminate\Events {
    class Dispatcher
    {
        public function dispatch($event, $payload = [], $halt = false) { return null; }
    }
}

namespace Illuminate\Routing {
    // Mirrors the public properties behind Route::uri()/getName()/getActionName().
    class Route
    {
        public $uri;
        public $action;
        public $methods = ['GET', 'HEAD'];

        public function __construct($uri, $action)
        {
            $this->uri = $uri;
            $this->action = $action;
        }

        // Laravel's Route has a __get for parameters; it must not be consulted.
        public function __get($key) { throw new \RuntimeException("__get($key)"); }

        public function run() { return null; }
    }
}

namespace Illuminate\Routing\Events {
    class RouteMatched
    {
        public $route;
        public $request;

        public function __construct($route, $request = null)
        {
            $this->route = $route;
            $this->request = $request;
        }
    }
}

namespace Illuminate\Foundation\Http\Events {
    class RequestHandled {}
}

namespace Illuminate\Cache\Events {
    class CacheHit { public $key = 'user:1'; public $storeName = 'redis'; }
}

namespace Illuminate\Log\Events {
    class MessageLogged
    {
        public $level = 'info';
        public $message = 'hello';
        public $context = [];
    }
}

namespace {
    use Illuminate\Events\Dispatcher;
    use Illuminate\Foundation\Http\Events\RequestHandled;
    use Illuminate\Routing\Events\RouteMatched;
    use Illuminate\Routing\Route;
    use Symfony\Component\VarDumper\VarDumper;

    $d = new Dispatcher();

    switch ($_GET['case'] ?? 'full') {
        case 'full':
            $d->dispatch(new RouteMatched(new Route('orders/{order}', [
                'uses' => 'App\Http\Controllers\OrderController@show',
                'controller' => 'App\Http\Controllers\OrderController@show',
                'as' => 'orders.show',
                'middleware' => ['web'],
            ])));
            VarDumper::dump(['hello' => 'world']);
            $pdo = new PDO('sqlite::memory:');
            $pdo->exec('CREATE TABLE users (id INTEGER, name TEXT)');
            $ins = $pdo->prepare('INSERT INTO users (id, name) VALUES (?, ?)');
            $ins->execute([1, 'Ada']);
            $ins->execute([2, 'Grace']);
            // A deferred read: its frame is emitted at fetchAll, after the dump
            // below, but its t_us must be the execute start.
            $sel = $pdo->prepare('SELECT * FROM users WHERE id > ?');
            $sel->execute([0]);
            usleep(2000);
            VarDumper::dump('after select');
            $sel->fetchAll();
            $d->dispatch(new Illuminate\Cache\Events\CacheHit());
            $d->dispatch(new Illuminate\Log\Events\MessageLogged());
            VarDumper::dump('last');
            break;

        case 'closure':
            $d->dispatch(new RouteMatched(new Route('/', ['uses' => function () { return 1; }])));
            break;

        case 'badroute':
            // A good match, then one whose action is not an array: the bad one
            // must not overwrite the good one (nor report a fake "Closure").
            $d->dispatch(new RouteMatched(new Route('users/{user}', [
                'controller' => 'App\Http\Controllers\UserController@show',
                'as' => 'users.show',
            ])));
            $d->dispatch(new RouteMatched(new Route('broken', 'not-an-array')));
            break;

        case 'noroute':
            VarDumper::dump('no route here');
            break;

        case 'drop':
            VarDumper::dump('first');
            usleep(300000); // the sink reads one line, then hangs up
            for ($i = 0; $i < 5; $i++) {
                VarDumper::dump("after hangup $i");
                usleep(50000);
            }
            break;

        case 'lifecycle':
            // The non-matching strings must not mark Booted; the second run()
            // and RequestHandled check first-wins and last-wins respectively.
            $d->dispatch('bootstrapping: Illuminate\Foundation\Bootstrap\BootProviders');
            $d->dispatch('bootstrapped: Illuminate\Foundation\Bootstrap\LoadConfiguration');
            $d->dispatch('bootstrapped: Illuminate\Foundation\Bootstrap\BootProviders');
            $route = new Route('orders/{order}', [
                'controller' => 'App\Http\Controllers\OrderController@show',
                'as' => 'orders.show',
            ]);
            $d->dispatch(new RouteMatched($route));
            $route->run();
            usleep(20000);
            $route->run();
            $d->dispatch(new RequestHandled());
            usleep(20000);
            $d->dispatch(new RequestHandled());
            break;
    }

    echo "ok\n";
}
